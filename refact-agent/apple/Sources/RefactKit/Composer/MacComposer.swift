#if os(macOS)
  import AppKit
  import SwiftUI

  extension EnvironmentValues {
    @Entry var composerEditorLimit: CGFloat = 250
    @Entry var composerInline = false
  }

  enum MacComposerKeys {
    enum Action { case send, newline, collapse, ignore, system }

    static func action(
      keyCode: UInt16, modifiers: NSEvent.ModifierFlags, marked: Bool, repeating: Bool
    ) -> Action {
      guard !marked else { return .system }
      let flags = modifiers.intersection([.command, .control, .option, .shift])
      if keyCode == 53 && flags.isEmpty { return .collapse }
      guard keyCode == 36 || keyCode == 76 else { return .system }
      if flags == .shift || flags == .option { return .newline }
      guard flags.isEmpty || flags == .command else { return .system }
      return repeating ? .ignore : .send
    }
  }

  @MainActor final class MacComposerFocus {
    weak var view: NSTextView?
    var composing: Bool { view?.hasMarkedText() == true }

    func focus() {
      guard let view, view.isEditable else { return }
      view.window?.makeFirstResponder(view)
    }
  }

  final class MacPromptTextView: NSTextView {
    var submit: (() -> Void)?
    var collapse: (() -> Void)?
    private let draftUndo = UndoManager()
    override var undoManager: UndoManager? { draftUndo }

    func syncDraft(_ text: String) {
      guard !hasMarkedText(), string != text else { return }
      string = text
      draftUndo.removeAllActions()
      let end = NSRange(location: text.utf16.count, length: 0)
      setSelectedRange(end)
      scrollRangeToVisible(end)
    }

    private func handle(_ event: NSEvent) -> Bool {
      guard isEditable, event.type == .keyDown, window?.firstResponder === self else { return false }
      switch MacComposerKeys.action(
        keyCode: event.keyCode, modifiers: event.modifierFlags,
        marked: hasMarkedText(), repeating: event.isARepeat
      ) {
      case .send: submit?()
      case .newline: insertNewline(nil)
      case .collapse:
        guard let collapse else { return false }
        collapse()
      case .ignore: break
      case .system: return false
      }
      return true
    }

    override func keyDown(with event: NSEvent) {
      if !handle(event) { super.keyDown(with: event) }
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
      if event.modifierFlags.contains(.command), handle(event) { return true }
      return super.performKeyEquivalent(with: event)
    }
  }

  private final class MacPromptScrollView: NSScrollView {
    override func tile() {
      super.tile()
      guard let text = documentView as? MacPromptTextView else { return }
      let viewport = contentView.bounds.size
      guard viewport.height > 0, text.minSize.height != viewport.height else { return }
      text.minSize = NSSize(width: 0, height: viewport.height)
      text.sizeToFit()
    }
  }

  struct MacPromptEditor: NSViewRepresentable {
    @Binding var draft: String
    let focus: MacComposerFocus
    let submit: () -> Void
    let collapse: (() -> Void)?
    let limit: CGFloat

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: NSScrollView, context: Context) -> CGSize? {
      guard let width = proposal.width, width.isFinite,
        let text = nsView.documentView as? MacPromptTextView, let font = text.font else { return nil }
      let padding = text.textContainer?.lineFragmentPadding ?? 0
      let height = MacComposerLayout.height(expanded: collapse != nil, limit: limit) {
        MacComposerLayout.measure(draft, font: font, width: width - 2 * padding)
      }
      return CGSize(width: width, height: min(height, max(28, proposal.height ?? height)))
    }

    func makeCoordinator() -> Coordinator { Coordinator(draft: $draft) }

    func makeNSView(context: Context) -> NSScrollView {
      let scroll = MacPromptScrollView()
      scroll.drawsBackground = false
      scroll.hasVerticalScroller = true
      scroll.autohidesScrollers = true
      let text = MacPromptTextView(frame: scroll.contentView.bounds)
      text.isRichText = false
      text.importsGraphics = false
      text.drawsBackground = false
      text.allowsUndo = true
      text.isAutomaticQuoteSubstitutionEnabled = false
      text.isAutomaticDashSubstitutionEnabled = false
      text.isAutomaticTextReplacementEnabled = false
      text.isAutomaticSpellingCorrectionEnabled = false
      text.font = .systemFont(ofSize: 14)
      text.textColor = .labelColor
      text.textContainerInset = NSSize(width: 0, height: 3)
      text.minSize = .zero
      text.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
      text.isVerticallyResizable = true
      text.isHorizontallyResizable = false
      text.autoresizingMask = [.width]
      text.textContainer?.containerSize = NSSize(width: scroll.contentSize.width, height: CGFloat.greatestFiniteMagnitude)
      text.textContainer?.widthTracksTextView = true
      text.textContainer?.heightTracksTextView = false
      text.setAccessibilityLabel("Message")
      text.setAccessibilityHelp("Return to send or queue. Shift-Return or Option-Return inserts a new line. Escape collapses an expanded editor.")
      text.delegate = context.coordinator
      scroll.documentView = text
      focus.view = text
      return scroll
    }

    func updateNSView(_ scroll: NSScrollView, context: Context) {
      guard let text = scroll.documentView as? MacPromptTextView else { return }
      context.coordinator.session = context.environment.macAppSession
      context.coordinator.draft = $draft
      text.submit = submit
      text.collapse = collapse
      if text.isEditable != context.environment.isEnabled { text.isEditable = context.environment.isEnabled }
      text.syncDraft(draft)
    }

    static func dismantleNSView(_ scroll: NSScrollView, coordinator: Coordinator) {
      guard let text = scroll.documentView as? MacPromptTextView else { return }
      text.delegate = nil
      text.submit = nil
      text.collapse = nil
    }

    final class Coordinator: NSObject, NSTextViewDelegate {
      weak var session: MacAppSession?
      var draft: Binding<String>
      func textDidBeginEditing(_ notification: Notification) { session?.layout.activate(MacAppLayout.chat) }
      init(draft: Binding<String>) { self.draft = draft }

      func textDidChange(_ notification: Notification) {
        guard let text = notification.object as? NSTextView else { return }
        draft.wrappedValue = text.string
      }
    }
  }

  struct MacComposerLayout: Equatable {
    let showPermissionText: Bool
    let showUsageText: Bool
    let showQuotaText: Bool
    let scrollTools: Bool

    init(width: CGFloat) {
      showPermissionText = width >= 460
      showUsageText = width >= 390
      showQuotaText = width >= 330
      scrollTools = width < 260
    }

    static func measure(_ draft: String, font: NSFont, width: CGFloat) -> CGFloat {
      guard !draft.isEmpty, width > 0 else { return 28 }
      // A trailing newline has a caret line, but no glyph bounds.
      let text = draft.last?.isNewline == true ? draft + " " : draft
      let rect = (text as NSString).boundingRect(
        with: NSSize(width: width, height: 84), options: [.usesLineFragmentOrigin, .usesFontLeading],
        attributes: [.font: font])
      return ceil(rect.height) + 6
    }

    static func height(expanded: Bool, limit: CGFloat, content: () -> CGFloat = { 28 }) -> CGFloat {
      let target: CGFloat = expanded ? 280 : min(84, max(28, content()))
      return min(target, max(28, limit))
    }
  }

  struct MacComposer<Header: View, Attachments: View, Actions: View>: View {
    @Binding var draft: String
    let placeholder: String
    let focus: MacComposerFocus
    let submit: () -> Void
    @ViewBuilder let header: () -> Header
    @ViewBuilder let attachments: () -> Attachments
    @ViewBuilder let actions: (MacComposerLayout) -> Actions
    @Environment(\.composerEditorLimit) private var limit
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var expanded = false
    @State private var layout = MacComposerLayout(width: 308)

    private func toggleExpansion() {
      withAnimation(reduceMotion ? nil : .snappy(duration: 0.2)) { expanded.toggle() }
      focus.focus()
    }

    var body: some View {
      VStack(alignment: .leading, spacing: 5) {
        HStack(spacing: 5) {
          Group {
            if layout.scrollTools {
              ScrollView(.horizontal) { HStack(spacing: 5) { header() } }.scrollBounceBehavior(.basedOnSize)
            } else {
              header()
            }
          }
          .environment(\.composerInline, true)
          Spacer(minLength: 0)
          Button(action: toggleExpansion) {
            Label(expanded ? "Collapse editor" : "Expand editor",
              systemImage: expanded ? "arrow.down.right.and.arrow.up.left" : "arrow.up.left.and.arrow.down.right")
              .labelStyle(.iconOnly).actionTarget()
          }
          .buttonStyle(.plain)
          .foregroundStyle(.secondary)
          .help(expanded ? "Collapse editor · Esc" : "Expand editor")
        }
        .layoutPriority(1)
        attachments()
        MacPromptEditor(draft: $draft, focus: focus, submit: submit,
          collapse: expanded ? toggleExpansion : nil, limit: limit)
          .frame(minWidth: 0, maxWidth: .infinity)
          .overlay(alignment: .topLeading) {
            if draft.isEmpty {
              Text(placeholder).font(.system(size: 14)).foregroundStyle(.secondary)
                .padding(.leading, 5).padding(.top, 3)
                .allowsHitTesting(false).accessibilityHidden(true)
            }
          }
          .help("Return or ⌘Return to send or queue · Shift-Return or Option-Return for a new line")
        actions(layout).layoutPriority(1)
      }
      .onGeometryChange(for: MacComposerLayout.self) { MacComposerLayout(width: $0.size.width) } action: {
        layout = $0
      }
      .padding(8)
      .background(Color(nsColor: .textBackgroundColor), in: RoundedRectangle(cornerRadius: 14))
      .overlay { RoundedRectangle(cornerRadius: 14).strokeBorder(.quaternary).allowsHitTesting(false) }
    }
  }
#endif
