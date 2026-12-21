import SwiftUI

/// Native rendering of a chat message's Markdown, at parity with the web
/// transcript (`gui/src/components/Markdown`).
///
/// Code is highlighted and copyable; links open only for `http`, `https` and
/// `mailto`; `refact://artifact/…` links become lazily loaded, authorized
/// previews; tables, lists, quotes and math render natively; `svg`, `mermaid`
/// and `html` fences render in isolated, offline web views. On watchOS the
/// same document uses native drawing and compact text instead.
struct RichContent: View {
  let text: String
  let api: APIClient
  let chatID: String

  init(text: String, api: APIClient, chatID: String) {
    self.text = text
    self.api = api
    self.chatID = chatID
  }

  var body: some View {
    RichPreparedDocument(text: text) { document in
      #if os(watchOS)
        RichWatchBlocks(blocks: document.blocks, context: RichContext(api: api, chatID: chatID))
      #else
        RichDocumentView(document: document, context: RichContext(api: api, chatID: chatID))
      #endif
    }
  }
}

/// Short messages retain intrinsic width and exact sizing. Long messages and
/// lists create only rows near the viewport, without materializing index pairs.
struct RichRows<Row: View>: View {
  let count: Int
  let spacing: CGFloat
  @ViewBuilder let row: (Int) -> Row

  var body: some View {
    let rows = ForEach(0..<count, id: \.self, content: row)
    if count > 32 {
      LazyVStack(alignment: .leading, spacing: spacing) { rows }
    } else {
      VStack(alignment: .leading, spacing: spacing) { rows }
    }
  }
}

/// A live stream supplies its own blocks. Keep the same child hierarchy through
/// completion, but never show blocks from an unrelated revision as a placeholder.
struct RichPreparedDocument<Content: View>: View {
  let text: String
  var streaming = false
  var live: RichDocument?
  @ViewBuilder let content: (RichDocument) -> Content
  @State private var loaded: (RichSource, RichDocument)?

  var body: some View {
    let request = streaming ? nil : RichSource(text: text)
    let ready = request.flatMap { source in
      loaded.flatMap { $0.0 == source ? $0.1 : nil } ?? RichDocumentCache.shared.immediate(source.text)
    }
    Group {
      if let document = ready ?? live {
        content(document).modifier(HistoryEntrance(enabled: loaded?.0 == request && request != nil))
      } else {
        HistoryLoading(label: "Formatting message…")
          .font(.caption)
          .frame(maxWidth: .infinity, minHeight: 80)
      }
    }
    .task(id: request) {
      guard let request, request.text.utf8.count > RichDocumentCache.immediateBytes,
        loaded?.0 != request else { return }
      let document: RichDocument?
      if let ready { document = ready }
      else { document = await RichDocumentCache.worker.render(request.text) }
      guard let document, !Task.isCancelled else { return }
      loaded = (request, document)
    }
  }
}

/// One fence rendered on its own, for explicit file previews: `html`, `svg`,
/// `mermaid` or any code language.
struct RichFenceView: View {
  let language: String
  let code: String
  var closed = true

  var body: some View {
    let lang = language.lowercased()
    #if os(watchOS)
      RichWatchBlocks(blocks: [.code(language: lang, code: code, closed: closed)])
    #else
      switch RichFence.kind(language: lang, closed: closed) {
      case .mermaid: RichMermaidBlock(code: code)
      case .svg: RichSVGBlock(code: code)
      case .html: RichHTMLBlock(code: code)
      case .code: RichCodeBlock(language: lang, code: code, incomplete: !closed)
      }
    #endif
  }

  /// Fence language for a file name: `html`/`htm` → `html`, `svg` → `svg`,
  /// `mmd`/`mermaid` → `mermaid`, otherwise the lowercased extension.
  static func language(forFileName name: String) -> String {
    let ext = RichArtifactKind.fileExtension(name)
    switch ext {
    case "htm", "html", "xhtml": return "html"
    case "mmd", "mermaid": return "mermaid"
    default: return ext
    }
  }
}

#if !os(watchOS)
/// Routes link taps: system for web links, a sheet for artifacts, the host
/// app for internal links, nothing for anything else.
struct RichDocumentView: View {
  let document: RichDocument
  let context: RichContext
  @Environment(\.richInternalLinkHandler) private var internalLink
  @State private var presented: RichArtifactLink?
  @State private var linkError: String?

  var body: some View {
    VStack(alignment: .leading, spacing: 8) {
      if let linkError {
        RichNotice(text: linkError, systemImage: "exclamationmark.circle", tone: .error)
          .padding(.horizontal, -10)
          .accessibilityAddTraits(.updatesFrequently)
      }
      RichBlocksView(blocks: document.blocks, context: context)
    }
    .environment(\.openURL, OpenURLAction { url in route(url) })
    .sheet(item: $presented) { link in
      RichArtifactSheet(link: link, context: context)
    }
  }

  private func route(_ url: URL) -> OpenURLAction.Result {
    switch RichLinkRoute(url) {
    case .artifact(let link):
      linkError = nil
      presented = link
      return .handled
    case .internal:
      guard let internalLink else {
        linkError = "Internal link navigation is unavailable here."
        return .handled
      }
      if internalLink(url) {
        linkError = nil
      } else {
        linkError = "This internal link could not be opened. The current view has been kept."
      }
      return .handled
    case .system:
      linkError = nil
      return .systemAction
    case .blocked:
      return .discarded
    }
  }
}
#endif

/// Decision for a tapped URL.
enum RichLinkRoute: Equatable {
  case artifact(RichArtifactLink)
  case `internal`
  case system
  case blocked

  init(_ url: URL) {
    let href = url.absoluteString
    if let artifact = RichURLPolicy.artifact(href) {
      self = .artifact(artifact)
    } else if href.hasPrefix(RichURLPolicy.artifactPrefix) {
      self = .blocked
    } else if href.hasPrefix("refact://") || RichURLPolicy.isContentRoute(href) {
      self = .internal
    } else if let scheme = url.scheme?.lowercased(), ["http", "https", "mailto"].contains(scheme) {
      self = .system
    } else {
      self = .blocked
    }
  }
}
