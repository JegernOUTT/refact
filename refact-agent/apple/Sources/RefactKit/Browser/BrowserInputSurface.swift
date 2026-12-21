import SwiftUI

#if os(macOS)
  import AppKit

  /// The live page's input layer on the Mac: mouse, trackpad, scroll, keys and IME text go to the
  /// session, which maps them onto the frame and queues them for `v1/browser/project/input`.
  struct BrowserInputSurface: NSViewRepresentable {
    let session: BrowserSession

    func makeNSView(context: Context) -> BrowserInputNSView {
      let view = BrowserInputNSView()
      view.session = session
      return view
    }

    func updateNSView(_ view: BrowserInputNSView, context: Context) {
      view.session = session
    }
  }

  final class BrowserInputNSView: NSView, NSTextInputClient {
    weak var session: BrowserSession?
    private var marked = NSAttributedString()
    private var tracking: NSTrackingArea?
    private var magnification = 0.0

    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override init(frame: NSRect) {
      super.init(frame: frame)
      focusRingType = .exterior
      setAccessibilityElement(true)
      setAccessibilityRole(.group)
      setAccessibilityLabel("Live browser page")
      setAccessibilityHelp("Click to control the page. Typing goes to the page while it has focus.")
    }

    required init?(coder: NSCoder) { nil }

    override var focusRingMaskBounds: NSRect { bounds }
    override func drawFocusRingMask() { bounds.fill() }

    override func updateTrackingAreas() {
      super.updateTrackingAreas()
      if let tracking { removeTrackingArea(tracking) }
      let area = NSTrackingArea(
        rect: .zero, options: [.mouseMoved, .mouseEnteredAndExited, .activeInKeyWindow, .inVisibleRect],
        owner: self)
      addTrackingArea(area)
      tracking = area
    }

    private func point(_ event: NSEvent) -> CGPoint { convert(event.locationInWindow, from: nil) }
    private func time(_ event: NSEvent) -> Double { (event.timestamp * 1000).rounded() }

    private func modifiers(_ event: NSEvent) -> [String] {
      Self.keyFlags(event.modifierFlags, key: "").modifiers
    }

    private static func keyFlags(_ flags: NSEvent.ModifierFlags, key: String) -> BrowserKeyEvent {
      BrowserKeyEvent(
        key: key, shift: flags.contains(.shift), control: flags.contains(.control),
        option: flags.contains(.option), command: flags.contains(.command))
    }

    private static func button(_ number: Int) -> PointerButton {
      switch number {
      case 0: return .left
      case 1: return .right
      case 2: return .middle
      default: return .none
      }
    }

    override func mouseDown(with event: NSEvent) {
      window?.makeFirstResponder(self)
      session?.pointerDown(
        at: point(event), in: bounds, button: .left, clickCount: event.clickCount,
        modifiers: modifiers(event), t: time(event))
    }

    override func mouseDragged(with event: NSEvent) {
      session?.pointerMove(at: point(event), in: bounds, modifiers: modifiers(event), t: time(event))
    }

    override func mouseUp(with event: NSEvent) {
      session?.pointerUp(
        at: point(event), in: bounds, button: .left, clickCount: event.clickCount,
        modifiers: modifiers(event), t: time(event))
    }

    override func rightMouseDown(with event: NSEvent) {
      window?.makeFirstResponder(self)
      session?.contextClick(at: point(event), in: bounds, modifiers: modifiers(event))
    }

    override func otherMouseDown(with event: NSEvent) {
      guard Self.button(event.buttonNumber) == .middle else { return }
      window?.makeFirstResponder(self)
      session?.pointerDown(
        at: point(event), in: bounds, button: .middle, clickCount: event.clickCount,
        modifiers: modifiers(event), t: time(event))
    }

    override func otherMouseDragged(with event: NSEvent) { mouseDragged(with: event) }

    override func otherMouseUp(with event: NSEvent) {
      guard Self.button(event.buttonNumber) == .middle else { return }
      session?.pointerUp(
        at: point(event), in: bounds, button: .middle, clickCount: event.clickCount,
        modifiers: modifiers(event), t: time(event))
    }

    override func mouseMoved(with event: NSEvent) {
      session?.pointerMove(at: point(event), in: bounds, modifiers: modifiers(event), t: time(event))
    }

    override func mouseEntered(with event: NSEvent) { session?.recoverSpatialInput() }

    override func scrollWheel(with event: NSEvent) {
      let scale = event.hasPreciseScrollingDeltas ? 1.0 : 16.0
      session?.wheel(
        at: point(event), in: bounds, dx: -Double(event.scrollingDeltaX) * scale,
        dy: -Double(event.scrollingDeltaY) * scale, modifiers: modifiers(event))
    }

    override func magnify(with event: NSEvent) {
      if event.phase == .began { magnification = 0 }
      magnification += Double(event.magnification)
      if magnification > 0.25 {
        magnification = 0
        session?.setZoom(.zoomIn)
      } else if magnification < -0.25 {
        magnification = 0
        session?.setZoom(.zoomOut)
      }
    }

    /// The DOM view of a key event: named keys from function-key characters, chords by their unmodified
    /// character, typed characters as produced.
    static func keyEvent(_ event: NSEvent) -> BrowserKeyEvent? {
      let flags = event.modifierFlags
      let bare = event.charactersIgnoringModifiers ?? ""
      let typed = event.characters ?? ""
      var key: String
      if bare.unicodeScalars.count == 1, let scalar = bare.unicodeScalars.first,
        let named = BrowserKeys.namedKey(forScalar: scalar.value)
      {
        key = named
      } else if flags.contains(.command) || flags.contains(.control) {
        key = bare
      } else {
        key = typed.isEmpty ? bare : typed
      }
      if key.isEmpty { return nil }
      if key == "\u{1B}" { key = "Escape" }
      var result = keyFlags(flags, key: key)
      result.code = BrowserKeys.code(macKeyCode: event.keyCode)
      result.isRepeat = event.isARepeat
      return result
    }

    override func keyDown(with event: NSEvent) {
      if hasMarkedText() {
        _ = inputContext?.handleEvent(event)
        return
      }
      guard let session, let key = Self.keyEvent(event) else {
        super.keyDown(with: event)
        return
      }
      switch BrowserKeys.route(key, navigating: session.navigating) {
      case .text:
        if inputContext?.handleEvent(event) != true { interpretKeyEvents([event]) }
      case .host:
        super.keyDown(with: event)
      default:
        session.key(key)
      }
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
      guard event.type == .keyDown, window?.firstResponder === self, let session,
        let key = Self.keyEvent(event)
      else { return super.performKeyEquivalent(with: event) }
      switch BrowserKeys.route(key, navigating: session.navigating) {
      case .host, .text: return super.performKeyEquivalent(with: event)
      default: return session.key(key)
      }
    }

    override func becomeFirstResponder() -> Bool {
      session?.recoverSpatialInput()
      return super.becomeFirstResponder()
    }

    override func resignFirstResponder() -> Bool {
      marked = NSAttributedString()
      inputContext?.discardMarkedText()
      session?.letGo()
      return super.resignFirstResponder()
    }

    override func doCommand(by selector: Selector) {}

    // MARK: NSTextInputClient (committed text only; marked text stays local until committed)

    func insertText(_ string: Any, replacementRange: NSRange) {
      let text = (string as? NSAttributedString)?.string ?? (string as? String) ?? ""
      marked = NSAttributedString()
      session?.text(text)
    }

    func setMarkedText(_ string: Any, selectedRange: NSRange, replacementRange: NSRange) {
      marked = (string as? NSAttributedString) ?? NSAttributedString(string: string as? String ?? "")
    }

    func unmarkText() { marked = NSAttributedString() }

    func selectedRange() -> NSRange { NSRange(location: NSNotFound, length: 0) }

    func markedRange() -> NSRange {
      marked.length > 0 ? NSRange(location: 0, length: marked.length) : NSRange(location: NSNotFound, length: 0)
    }

    func hasMarkedText() -> Bool { marked.length > 0 }

    func attributedSubstring(forProposedRange range: NSRange, actualRange: NSRangePointer?)
      -> NSAttributedString?
    { nil }

    func validAttributesForMarkedText() -> [NSAttributedString.Key] { [] }

    func firstRect(forCharacterRange range: NSRange, actualRange: NSRangePointer?) -> NSRect {
      guard let window else { return .zero }
      let rect = convert(NSRect(x: bounds.midX, y: bounds.midY, width: 1, height: 1), to: nil)
      return window.convertToScreen(rect)
    }

    func characterIndex(for point: NSPoint) -> Int { NSNotFound }
  }

#elseif os(iOS)
  import UIKit

  /// The live page's input layer on iPhone and iPad: tap clicks, a one-finger pan scrolls, press-and-hold
  /// drags, a two-finger tap is a secondary click, a pointer hovers, and the keyboard (on request or a
  /// hardware one) types into the page.
  struct BrowserInputSurface: UIViewRepresentable {
    let session: BrowserSession
    @Binding var keyboard: Bool

    func makeUIView(context: Context) -> BrowserTouchView {
      let view = BrowserTouchView()
      view.session = session
      view.onKeyboardChange = { shown in
        DispatchQueue.main.async { if keyboard != shown { keyboard = shown } }
      }
      return view
    }

    func updateUIView(_ view: BrowserTouchView, context: Context) {
      view.session = session
      view.onKeyboardChange = { shown in
        DispatchQueue.main.async { if keyboard != shown { keyboard = shown } }
      }
      if keyboard && !view.isFirstResponder {
        _ = view.becomeFirstResponder()
      } else if !keyboard && view.isFirstResponder {
        _ = view.resignFirstResponder()
      }
    }
  }

  final class BrowserTouchView: UIView, UIKeyInput, UIGestureRecognizerDelegate {
    weak var session: BrowserSession?
    var onKeyboardChange: (Bool) -> Void = { _ in }
    private var lastTap: (time: TimeInterval, point: CGPoint, count: Int)?
    private var panOrigin = CGPoint.zero
    private var panLast = CGPoint.zero

    var autocorrectionType: UITextAutocorrectionType = .no
    var autocapitalizationType: UITextAutocapitalizationType = .none
    var spellCheckingType: UITextSpellCheckingType = .no
    var smartQuotesType: UITextSmartQuotesType = .no
    var smartDashesType: UITextSmartDashesType = .no
    var smartInsertDeleteType: UITextSmartInsertDeleteType = .no
    var keyboardType: UIKeyboardType = .default

    override init(frame: CGRect) {
      super.init(frame: frame)
      isMultipleTouchEnabled = true
      backgroundColor = .clear
      isAccessibilityElement = true
      accessibilityLabel = "Live browser page"
      accessibilityHint = "Tap to click, drag to scroll, touch and hold to drag on the page."
      accessibilityTraits = [.allowsDirectInteraction]

      let twoFinger = UITapGestureRecognizer(target: self, action: #selector(secondaryTapped(_:)))
      twoFinger.numberOfTouchesRequired = 2
      addGestureRecognizer(twoFinger)
      let tap = UITapGestureRecognizer(target: self, action: #selector(tapped(_:)))
      tap.require(toFail: twoFinger)
      addGestureRecognizer(tap)
      let hold = UILongPressGestureRecognizer(target: self, action: #selector(held(_:)))
      hold.minimumPressDuration = 0.35
      addGestureRecognizer(hold)
      let pan = UIPanGestureRecognizer(target: self, action: #selector(panned(_:)))
      pan.maximumNumberOfTouches = 2
      pan.allowedScrollTypesMask = .all
      addGestureRecognizer(pan)
      addGestureRecognizer(UIHoverGestureRecognizer(target: self, action: #selector(hovered(_:))))
    }

    required init?(coder: NSCoder) { nil }

    private func time(_ recognizer: UIGestureRecognizer) -> Double {
      (ProcessInfo.processInfo.systemUptime * 1000).rounded()
    }

    private func modifiers(_ recognizer: UIGestureRecognizer) -> [String] {
      Self.flags(recognizer.modifierFlags, key: "").modifiers
    }

    private static func flags(_ flags: UIKeyModifierFlags, key: String) -> BrowserKeyEvent {
      BrowserKeyEvent(
        key: key, shift: flags.contains(.shift), control: flags.contains(.control),
        option: flags.contains(.alternate), command: flags.contains(.command))
    }

    @objc private func tapped(_ recognizer: UITapGestureRecognizer) {
      guard let session else { return }
      let point = recognizer.location(in: self)
      let now = ProcessInfo.processInfo.systemUptime
      var count = 1
      if let last = lastTap, now - last.time < 0.4, hypot(point.x - last.point.x, point.y - last.point.y) < 12 {
        count = last.count + 1
      }
      lastTap = (now, point, count)
      let mods = modifiers(recognizer)
      let t = time(recognizer)
      if session.pointerDown(at: point, in: bounds, button: .left, clickCount: count, modifiers: mods, t: t) {
        session.pointerUp(at: point, in: bounds, button: .left, clickCount: count, modifiers: mods, t: t)
      }
    }

    @objc private func secondaryTapped(_ recognizer: UITapGestureRecognizer) {
      session?.contextClick(at: recognizer.location(in: self), in: bounds, modifiers: modifiers(recognizer))
    }

    @objc private func held(_ recognizer: UILongPressGestureRecognizer) {
      guard let session else { return }
      let point = recognizer.location(in: self)
      let mods = modifiers(recognizer)
      switch recognizer.state {
      case .began:
        session.pointerDown(at: point, in: bounds, button: .left, clickCount: 1, modifiers: mods, t: time(recognizer))
      case .changed:
        session.pointerMove(at: point, in: bounds, modifiers: mods, t: time(recognizer))
      case .ended:
        session.pointerUp(at: point, in: bounds, button: .left, clickCount: 1, modifiers: mods, t: time(recognizer))
      case .cancelled, .failed:
        session.letGo()
      default:
        break
      }
    }

    @objc private func panned(_ recognizer: UIPanGestureRecognizer) {
      guard let session else { return }
      let translation = recognizer.translation(in: self)
      switch recognizer.state {
      case .began:
        panOrigin = recognizer.location(in: self)
        panLast = translation
      case .changed:
        let dx = Double(translation.x - panLast.x)
        let dy = Double(translation.y - panLast.y)
        panLast = translation
        session.wheel(at: panOrigin, in: bounds, dx: -dx, dy: -dy, modifiers: modifiers(recognizer))
      default:
        break
      }
    }

    @objc private func hovered(_ recognizer: UIHoverGestureRecognizer) {
      switch recognizer.state {
      case .began:
        session?.recoverSpatialInput()
        fallthrough
      case .changed:
        session?.pointerMove(
          at: recognizer.location(in: self), in: bounds, modifiers: modifiers(recognizer), t: time(recognizer))
      default:
        break
      }
    }

    // MARK: Keyboard

    override var canBecomeFirstResponder: Bool { true }

    override func becomeFirstResponder() -> Bool {
      let became = super.becomeFirstResponder()
      if became { onKeyboardChange(true) }
      return became
    }

    override func resignFirstResponder() -> Bool {
      let resigned = super.resignFirstResponder()
      if resigned {
        session?.letGo()
        onKeyboardChange(false)
      }
      return resigned
    }

    var hasText: Bool { true }

    func insertText(_ text: String) {
      if text == "\n" {
        session?.key(BrowserKeyEvent(key: "Enter", code: "Enter"))
      } else {
        session?.text(text)
      }
    }

    func deleteBackward() {
      session?.key(BrowserKeyEvent(key: "Backspace", code: "Backspace"))
    }

    static func keyEvent(_ key: UIKey) -> BrowserKeyEvent? {
      let usage = key.keyCode.rawValue
      let flags = key.modifierFlags
      var name: String
      if let named = BrowserKeys.namedKey(hidUsage: usage) {
        name = named
      } else if flags.contains(.command) || flags.contains(.control) {
        name = key.charactersIgnoringModifiers
      } else {
        name = key.characters.isEmpty ? key.charactersIgnoringModifiers : key.characters
      }
      guard !name.isEmpty else { return nil }
      var event = Self.flags(flags, key: name)
      event.code = BrowserKeys.code(hidUsage: usage)
      return event
    }

    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
      var unhandled = Set<UIPress>()
      for press in presses {
        guard isFirstResponder, let session, let key = press.key, let browserKey = Self.keyEvent(key) else {
          unhandled.insert(press)
          continue
        }
        switch BrowserKeys.route(browserKey, navigating: session.navigating) {
        case .text, .host: unhandled.insert(press)
        default: if !session.key(browserKey) { unhandled.insert(press) }
        }
      }
      if !unhandled.isEmpty { super.pressesBegan(unhandled, with: event) }
    }
  }
#endif
