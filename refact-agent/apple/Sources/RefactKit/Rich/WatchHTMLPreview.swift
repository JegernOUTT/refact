#if os(watchOS)
import SwiftUI

struct WatchHTMLPreview: View {
  enum Source {
    case fence(String)
    case artifact(RichArtifactLink, RichContext)

    func load() async throws -> String {
      switch self {
      case .fence(let code): return code
      case .artifact(let link, let context):
        guard RichWatchPresentation(inert: context.inert).canPreview(link, chatID: context.chatID) else {
          throw RichArtifactError.unavailable
        }
        let item = try await RichArtifactLoader.resolve(link, api: context.api)
        guard item.exists, let bytes = item.bytes else { throw RichArtifactError.unavailable }
        guard bytes <= 64 * 1024 else { throw WatchPreviewIssue.tooLarge }
        try Task.checkCancellation()
        guard case .html(let html) = try await RichArtifactLoader.read(item, kind: .html, api: context.api, manual: false),
          html.utf8.count <= 64 * 1024 else { throw RichArtifactError.unavailable }
        return html
      }
    }
  }

  let source: Source
  var title = "Interactive HTML"
  @State private var presented = false

  var body: some View {
    Button { presented = true } label: {
      HStack(spacing: 5) {
        Image(systemName: "rectangle.and.hand.point.up.left")
        Text(verbatim: title).lineLimit(2)
        Spacer(minLength: 0)
        Image(systemName: "chevron.right").foregroundStyle(.tint)
      }.font(.footnote).actionTarget()
    }
    .buttonStyle(.plain)
    .accessibilityLabel(Text(verbatim: "Open " + title))
    .sheet(isPresented: $presented) { WatchHTMLReaderSheet(source: source) }
  }
}

private struct WatchHTMLReaderSheet: View {
  let source: WatchHTMLPreview.Source
  @State private var content: (html: String, document: WatchHTMLDocument)?
  @State private var error: String?
  @State private var confirm = false
  @State private var live = false
  @Environment(\.scenePhase) private var phase

  var body: some View {
    WatchReader(title: "Preview") {
      if let content {
        if !content.document.isEmpty {
          WatchHTMLNative(document: content.document)
          Divider()
          Text(content.document.hasScripts ? "Local controls only. Scripts need the paired iPhone." : "Watch controls are local and reset when closed.")
            .font(.caption2).foregroundStyle(.secondary)
        } else {
          Text("No supported Watch elements.").font(.caption)
        }
        if content.html.utf8.count <= WatchPreviewRequest.limit {
          Button("Live preview") { confirm = true }
            .alert("Use paired iPhone?", isPresented: $confirm) {
              Button("Send and run") { if phase == .active { live = true } }
              Button("Cancel", role: .cancel) {}
            } message: {
              Text("Sends this HTML, including its text and scripts, and your taps to Refact on your iPhone. Keep both apps open. Local edits won’t transfer.")
            }
        } else { Text("Live previews support up to 48 KB.").font(.caption) }
      } else if let error { Text(error).font(.caption) }
      else { HistoryLoading(label: "Loading preview") }
    }
    .sheet(isPresented: $live) {
      if let content { WatchLiveHTML(html: content.html) }
    }
    .onChange(of: phase) { _, next in
      if next != .active { live = false; confirm = false }
    }
    .task {
      guard content == nil else { return }
      do {
        let html = try await source.load()
        guard !html.isEmpty, html.utf8.count <= 64 * 1024 else {
          error = "Watch previews require 1 byte to 64 KB of HTML."
          return
        }
        let document = await Task.detached(priority: .userInitiated) { WatchHTMLDocument(html) }.value
        if !Task.isCancelled { content = (html, document) }
      } catch { if !Task.isCancelled { self.error = "Could not load this HTML preview." } }
    }
  }
}

private struct WatchLiveHTML: View {
  let html: String
  @Environment(\.dismiss) private var dismiss
  @Environment(\.scenePhase) private var phase
  @Environment(\.accessibilityReduceMotion) private var reduceMotion
  @State private var image: CGImage?
  @State private var error: String?
  @State private var channel = WatchPreviewChannel()
  @State private var updating = false
  @State private var action: Task<Void, Never>?
  @State private var started = false
  @State private var moved = false

  var body: some View {
    VStack(spacing: 0) {
      if let error {
        ScrollView { Text(error).font(.caption) }
      } else if let image {
        Image(decorative: image, scale: 2).resizable().scaledToFit()
          .overlay {
            GeometryReader { geometry in
              Color.clear.contentShape(Rectangle()).onTapGesture { point in
                let size = geometry.size
                guard size.width > 0, size.height > 0 else { return }
                perform(.tap, x: min(0.9999, max(0, point.x / size.width)),
                  y: min(0.9999, max(0, point.y / size.height)))
              }
            }
          }
          .allowsHitTesting(!updating && action == nil)
          .overlay {
            if moved { Text("Target changed. Tap again.").font(.caption2).background(.regularMaterial).allowsHitTesting(false) }
            else if action != nil { HistoryLoading(label: "Updating", compact: true) }
          }
          .accessibilityElement(children: .ignore).accessibilityLabel("Live preview from iPhone")
      } else { HistoryLoading(label: "Connecting") }
      HStack(spacing: 4) {
        Button("Close", systemImage: "xmark") { end(); dismiss() }
        if image != nil {
          Button("Page up", systemImage: "chevron.up") { perform(.up) }.disabled(updating || action != nil)
          Button("Page down", systemImage: "chevron.down") { perform(.down) }.disabled(updating || action != nil)
        }
      }.labelStyle(.iconOnly).controlSize(.small)
    }
    .task {
      guard !started, phase == .active else { return }
      started = true
      await refresh(.open)
      while !Task.isCancelled && error == nil {
        do { try await Task.sleep(for: .milliseconds(reduceMotion ? 2000 : 600)) } catch { return }
        if !updating && action == nil && error == nil { await refresh(.frame) }
      }
    }
    .onDisappear { end() }
    .onChange(of: phase) { _, next in if next != .active { end(); dismiss() } }
  }

  private func perform(_ command: WatchPreviewRequest.Action, x: Double? = nil, y: Double? = nil) {
    guard !updating, action == nil else { return }
    moved = false
    action = Task {
      defer { action = nil }
      if error == nil { await refresh(command, x: x, y: y) }
    }
  }

  private func refresh(_ command: WatchPreviewRequest.Action, x: Double? = nil, y: Double? = nil) async {
    guard phase == .active, !Task.isCancelled else { return }
    updating = true
    defer { updating = false }
    do {
      let data = try await channel.send(command, html: command == .open ? html : nil, x: x, y: y)
      guard let frame = WatchMedia.thumbnail(data), frame.width == 420, frame.height == 448 else {
        throw WatchPreviewIssue.invalid
      }
      if !Task.isCancelled { image = frame }
    } catch WatchPreviewIssue.moved {
      moved = true
    } catch {
      if !Task.isCancelled { self.error = error.localizedDescription; end() }
    }
  }

  private func end() {
    action?.cancel()
    channel.close()
    image = nil
  }
}
#endif
