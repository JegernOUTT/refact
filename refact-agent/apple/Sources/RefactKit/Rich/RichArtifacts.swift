import Foundation

/// Artifact file classes (`artifactKind.ts`).
enum RichArtifactKind: Equatable, Sendable {
  case image, svg, html, markdown, csv, tsv, text, none

  static let imageExtensions: Set<String> = ["png", "jpg", "jpeg", "gif", "webp"]
  static let textExtensions: Set<String> = [
    "c", "cc", "conf", "cpp", "cs", "css", "go", "h", "hpp", "ini", "java", "js", "json", "jsonl",
    "jsx", "kt", "log", "lua", "php", "py", "rb", "rs", "scss", "sh", "sql", "swift", "toml", "ts",
    "tsx", "txt", "xml", "yaml", "yml",
  ]

  init(fileName: String) {
    let ext = Self.fileExtension(fileName)
    if Self.imageExtensions.contains(ext) {
      self = .image
    } else if ext == "svg" {
      self = .svg
    } else if ext == "html" || ext == "htm" {
      self = .html
    } else if ext == "md" || ext == "mdx" {
      self = .markdown
    } else if ext == "csv" {
      self = .csv
    } else if ext == "tsv" {
      self = .tsv
    } else if Self.textExtensions.contains(ext) {
      self = .text
    } else {
      self = .none
    }
  }

  static func fileExtension(_ fileName: String) -> String {
    guard let dot = fileName.lastIndex(of: "."), dot > fileName.startIndex else { return "" }
    return fileName[fileName.index(after: dot)...].lowercased()
  }

  static func typeLabel(_ fileName: String) -> String {
    let ext = fileExtension(fileName)
    let labels = ["htm": "HTML", "md": "Markdown", "mdx": "Markdown", "txt": "Text", "log": "Log"]
    if ext.isEmpty { return "File" }
    return labels[ext] ?? ext.uppercased()
  }

  var byteLimit: Int {
    switch self {
    case .image: return 10 * 1024 * 1024
    case .html: return 1024 * 1024
    case .none: return 0
    default: return 2 * 1024 * 1024
    }
  }

  var lineCount: Int? {
    switch self {
    case .markdown: return 40
    case .csv, .tsv: return 24
    case .text: return 12
    default: return nil
    }
  }

  var systemImage: String {
    switch self {
    case .image: return "photo"
    case .svg: return "scribble.variable"
    case .html: return "safari"
    case .markdown: return "doc.richtext"
    case .csv, .tsv: return "tablecells"
    case .text: return "doc.plaintext"
    case .none: return "doc"
    }
  }
}

/// `GET v1/artifacts/resolve` response (`isArtifactResolveResponse`).
struct RichArtifactResolution: Equatable, Sendable {
  let chatID: String
  let relPath: String
  let path: String
  let artifactsDir: String
  let exists: Bool
  let bytes: Int?
  let modifiedAt: Int64?

  init?(_ json: JSON, link: RichArtifactLink) {
    func count<T: FixedWidthInteger>(_ value: JSON, as: T.Type) -> T?? {
      switch value {
      case .null: return .some(nil)
      case .number(let n):
        guard let int = T(exactly: n), int >= 0 else { return nil }
        return .some(int)
      default: return nil
      }
    }
    guard let chatID = json["chat_id"].string, chatID == link.chatID,
      let relPath = json["rel_path"].string, relPath == link.relPath,
      let path = json["path"].string, !path.isEmpty,
      let artifactsDir = json["artifacts_dir"].string,
      let exists = json["exists"].bool,
      let bytes = count(json["bytes"], as: Int.self),
      let modified = count(json["modified_at_ms"], as: Int64.self)
    else { return nil }
    self.chatID = chatID
    self.relPath = relPath
    self.path = path
    self.artifactsDir = artifactsDir
    self.exists = exists
    self.bytes = bytes
    self.modifiedAt = modified
  }
}

enum RichArtifactPreview: Equatable, Sendable {
  case image(Data)
  case svg(RichSVGDocument)
  case html(String)
  case markdown(String)
  case table([[String]])
  case text(String)
}

enum RichArtifactError: Error, LocalizedError, Equatable {
  case invalidResponse
  case unavailable

  var errorDescription: String? {
    switch self {
    case .invalidResponse: return "Invalid artifact resolve response."
    case .unavailable: return "Preview unavailable."
    }
  }
}

/// Authorized artifact access through the app's `APIClient` (bearer auth,
/// same server only). Nothing here runs until a card becomes visible.
enum RichArtifactLoader {
  static func resolve(_ link: RichArtifactLink, api: APIClient) async throws -> RichArtifactResolution {
    let json = try await api.json("v1/artifacts/resolve", query: ["chat_id": link.chatID, "path": link.relPath], responseLimit: 64 * 1024)
    guard let resolution = RichArtifactResolution(json, link: link) else { throw RichArtifactError.invalidResponse }
    return resolution
  }

  /// Workspace files use `GET v1/files/read`. `manual` (`POST v1/files/open`,
  /// for files outside the workspace roots) is only ever used after an
  /// explicit user action.
  static func read(_ resolution: RichArtifactResolution, kind: RichArtifactKind, api: APIClient, manual: Bool) async throws -> RichArtifactPreview {
    let file: JSON
    if manual {
      file = try await api.json("v1/files/open", method: "POST", body: .object(["path": .string(resolution.path)]))
    } else {
      var query = ["path": resolution.path]
      if let lines = kind.lineCount {
        query["line_start"] = "1"
        query["line_end"] = String(lines)
      }
      #if os(watchOS)
        let limit = kind == .html ? 512 * 1024 : 64 * 1024 * 1024
        file = try await api.json("v1/files/read", query: query, responseLimit: limit)
      #else
        file = try await api.json("v1/files/read", query: query)
      #endif
    }
    guard let preview = preview(kind: kind, file: file) else { throw RichArtifactError.unavailable }
    return preview
  }

  /// Port of `previewFromFile` (`useArtifactPreview.ts`).
  static func preview(kind: RichArtifactKind, file: JSON) -> RichArtifactPreview? {
    if kind == .image {
      guard let mime = file["image_mime"].string?.trimmingCharacters(in: .whitespaces).lowercased(),
        RichImageSource.rasterTypes.contains(mime), let base64 = file["image_data"].string,
        base64.count % 4 == 0, let data = Data(base64Encoded: base64), !data.isEmpty
      else { return nil }
      return .image(data)
    }
    if file["binary"].bool == true { return nil }
    guard let content = file["content"].string else { return nil }
    let truncated = file["truncated"].bool == true
    switch kind {
    case .svg:
      guard !truncated, case .success(let document) = RichSVG.sanitize(content) else { return nil }
      return .svg(document)
    case .html:
      return truncated ? nil : .html(content)
    case .markdown:
      return .markdown(head(content, kind.lineCount ?? 0))
    case .csv, .tsv:
      let rows = delimitedRows(head(content, kind.lineCount ?? 0), delimiter: kind == .csv ? "," : "\t")
      return rows.isEmpty ? nil : .table(rows)
    case .text:
      return .text(head(content, kind.lineCount ?? 0))
    default:
      return nil
    }
  }

  static func head(_ content: String, _ count: Int) -> String {
    content.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline).prefix(count).joined(separator: "\n")
  }

  /// Port of `parseDelimitedPreview`: at most 6 rows × 6 columns, RFC 4180 quotes.
  static func delimitedRows(_ content: String, delimiter: Character, maxRows: Int = 6, maxColumns: Int = 6) -> [[String]] {
    // Unicode scalars, not Characters: "\r\n" is one Character but two code
    // units in the web parser.
    let separator = delimiter.unicodeScalars.first ?? ","
    var rows: [[String]] = []
    var row: [String] = []
    var cell = String.UnicodeScalarView()
    var quoted = false
    let chars = Array(content.unicodeScalars)
    var i = 0
    func pushCell() {
      if row.count < maxColumns { row.append(String(cell)) }
      cell = String.UnicodeScalarView()
    }
    func pushRow() {
      pushCell()
      if row.contains(where: { !$0.isEmpty }) { rows.append(row) }
      row = []
    }
    while i < chars.count, rows.count < maxRows {
      let c = chars[i]
      if quoted {
        if c == "\"", i + 1 < chars.count, chars[i + 1] == "\"" {
          cell.append("\"")
          i += 2
          continue
        }
        if c == "\"" { quoted = false } else { cell.append(c) }
        i += 1
        continue
      }
      if c == "\"", cell.isEmpty {
        quoted = true
      } else if c == separator {
        pushCell()
      } else if c == "\n" {
        pushRow()
      } else if c != "\r" {
        cell.append(c)
      }
      i += 1
    }
    if rows.count < maxRows, !cell.isEmpty || !row.isEmpty { pushRow() }
    return rows
  }

  static func message(_ error: Error) -> String {
    if let failure = error as? HTTPFailure {
      if let detail = failure.detail, !detail.isEmpty { return detail }
      if failure.status == 404 { return "Chat has no resolvable artifacts location." }
    }
    return error.localizedDescription
  }
}

#if !os(watchOS)
import SwiftUI

@MainActor
final class RichArtifactModel: ObservableObject {
  enum Resolve: Equatable {
    case idle, loading
    case ready(RichArtifactResolution)
    case failed(String)
  }

  enum Preview: Equatable {
    case idle, loading
    case skipped(String?)
    case ready(RichArtifactPreview)
    case needsExplicitOpen(String?)
    case failed(String)
  }

  let link: RichArtifactLink
  let kind: RichArtifactKind
  @Published private(set) var resolve: Resolve = .idle
  @Published private(set) var preview: Preview = .idle

  init(link: RichArtifactLink) {
    self.link = link
    kind = RichArtifactKind(fileName: link.fileName)
  }

  func load(api: APIClient) async {
    resolve = .loading
    preview = .idle
    do {
      let resolution = try await RichArtifactLoader.resolve(link, api: api)
      resolve = .ready(resolution)
      await loadPreview(resolution, api: api, manual: false)
    } catch is CancellationError {
      resolve = .idle
    } catch {
      resolve = .failed(RichArtifactLoader.message(error))
    }
  }

  func openExplicitly(api: APIClient) async {
    guard case .ready(let resolution) = resolve else { return }
    await loadPreview(resolution, api: api, manual: true)
  }

  private func loadPreview(_ resolution: RichArtifactResolution, api: APIClient, manual: Bool) async {
    guard resolution.exists else {
      preview = .skipped(nil)
      return
    }
    guard kind != .none else {
      preview = .skipped("No preview")
      return
    }
    if let bytes = resolution.bytes, bytes > kind.byteLimit {
      preview = .skipped("Too large to preview (\(ByteCountFormatter.string(fromByteCount: Int64(bytes), countStyle: .file)))")
      return
    }
    preview = .loading
    do {
      preview = .ready(try await RichArtifactLoader.read(resolution, kind: kind, api: api, manual: manual))
    } catch let failure as HTTPFailure where failure.status == 403 && !manual {
      preview = .needsExplicitOpen(failure.detail)
    } catch is CancellationError {
      preview = .idle
    } catch {
      preview = .failed(RichArtifactLoader.message(error))
    }
  }
}

/// Preview card for a line holding only an artifact link (`ArtifactLinkCard`).
struct RichArtifactCard: View {
  let link: RichArtifactLink
  let title: String
  let context: RichContext
  var expanded = false
  @StateObject private var model: RichArtifactModel
  @State private var presented = false

  init(link: RichArtifactLink, title: String, context: RichContext, expanded: Bool = false) {
    self.link = link
    self.title = title
    self.context = context
    self.expanded = expanded
    _model = StateObject(wrappedValue: RichArtifactModel(link: link))
  }

  private var label: String { title.isEmpty ? link.fileName : title }

  var body: some View {
    VStack(alignment: .leading, spacing: 0) {
      previewArea
      footer
    }
    .frame(maxWidth: expanded ? .infinity : 560, alignment: .leading)
    .task(id: link) { await model.load(api: context.api) }
    .sheet(isPresented: $presented) {
      RichArtifactSheet(link: link, title: title, context: context)
    }
    .accessibilityElement(children: .contain)
    .accessibilityLabel("Artifact \(label)")
  }

  @ViewBuilder
  private var previewArea: some View {
    let maxHeight: CGFloat = expanded ? 640 : 280
    switch model.preview {
    case .ready(let preview):
      RichArtifactPreviewView(preview: preview, title: label, maxHeight: maxHeight, context: context, expanded: expanded)
    case .loading:
      ProgressView()
        .controlSize(.small)
        .frame(maxWidth: .infinity, minHeight: 96)
        .accessibilityLabel("Loading preview")
    case .needsExplicitOpen(let detail):
      VStack(alignment: .leading, spacing: 6) {
        Text("This file is outside the workspace, so its preview isn't loaded automatically.")
          .font(.caption)
          .foregroundStyle(.secondary)
        if let detail, !detail.isEmpty {
          Text(detail).font(.caption2).foregroundStyle(.tertiary).textSelection(.enabled)
        }
        Button("Load preview") { Task { await model.openExplicitly(api: context.api) } }
          .buttonStyle(.bordered)
          .dialogControls()
      }
      .padding(10)
    case .failed(let message):
      RichNotice(text: message, systemImage: "exclamationmark.triangle", tone: .warning)
    case .skipped(let reason?):
      Text(reason)
        .font(.caption)
        .foregroundStyle(.secondary)
        .frame(maxWidth: .infinity, minHeight: 44)
    case .idle, .skipped(nil):
      EmptyView()
    }
  }

  private var footer: some View {
    HStack(spacing: 10) {
      Image(systemName: problem ? "exclamationmark.triangle" : model.kind.systemImage)
        .foregroundStyle(problem ? AnyShapeStyle(.orange) : AnyShapeStyle(.secondary))
        .frame(width: 28, height: 28)
        .accessibilityHidden(true)
      VStack(alignment: .leading, spacing: 1) {
        Button {
          presented = true
        } label: {
          Text(label).font(.callout.weight(.medium)).lineLimit(1).truncationMode(.middle)
        }
        .buttonStyle(.plain)
        .disabled(expanded || !exists)
        .help(link.relPath)
        .accessibilityLabel("Open \(label)")
        Text(statusLine)
          .font(.caption)
          .foregroundStyle(.secondary)
          .lineLimit(1)
          .truncationMode(.middle)
      }
      Spacer(minLength: 4)
      if case .failed = model.resolve {
        RichIconButton(label: "Retry", systemImage: "arrow.clockwise") {
          Task { await model.load(api: context.api) }
        }
      }
      if case .ready(let resolution) = model.resolve, resolution.exists, RichPlatform.canCopy {
        RichCopyButton(text: resolution.path, label: "Copy path")
      }
    }
    .padding(.horizontal, 10)
    .padding(.vertical, 8)
  }

  private var exists: Bool {
    if case .ready(let resolution) = model.resolve { return resolution.exists }
    return false
  }

  private var problem: Bool {
    switch model.resolve {
    case .failed: return true
    case .ready(let resolution): return !resolution.exists
    default: return false
    }
  }

  private var statusLine: String {
    switch model.resolve {
    case .failed(let message): return "Artifact unavailable · \(link.relPath) · \(message)"
    case .ready(let resolution) where !resolution.exists: return "File not found · \(link.relPath)"
    case .ready(let resolution):
      return [
        RichArtifactKind.typeLabel(link.fileName),
        resolution.bytes.map { ByteCountFormatter.string(fromByteCount: Int64($0), countStyle: .file) },
        link.relPath,
      ].compactMap { $0 }.joined(separator: " · ")
    case .idle, .loading:
      return [RichArtifactKind.typeLabel(link.fileName), link.relPath].joined(separator: " · ")
    }
  }
}

struct RichArtifactPreviewView: View {
  let preview: RichArtifactPreview
  let title: String
  var maxHeight: CGFloat = 280
  let context: RichContext
  var expanded = false

  var body: some View {
    switch preview {
    case .image(let data):
      RichDecodedImage(data: data, alt: title, maxHeight: maxHeight)
    case .svg(let document):
      RichDrawingView(document: document, title: title, maxHeight: maxHeight)
    case .html(let html):
      RichInteractivePreview(html: html, title: title, maxHeight: Double(maxHeight))
    case .markdown(let text):
      ScrollView {
        RichPreparedDocument(text: text) { document in
          RichBlocksView(
            blocks: document.blocks,
            context: RichContext(api: context.api, chatID: context.chatID, inert: true), spacing: 6
          )
        }
        .font(.callout)
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
      }
      .frame(maxHeight: maxHeight)
    case .table(let rows):
      ScrollView(.horizontal) {
        Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 4) {
          ForEach(Array(rows.enumerated()), id: \.offset) { index, row in
            GridRow {
              ForEach(Array(row.enumerated()), id: \.offset) { _, cell in
                Text(cell)
                  .font(index == 0 ? Font.caption.weight(.semibold) : .caption)
                  .lineLimit(1)
              }
            }
          }
        }
        .padding(10)
      }
    case .text(let text):
      ScrollView {
        RichCodeBlock(language: RichArtifactKind.fileExtension(title), code: text)
      }.frame(maxHeight: maxHeight)
    }
  }
}

struct RichArtifactSheet: View {
  let link: RichArtifactLink
  var title = ""
  let context: RichContext
  @Environment(\.dismiss) private var dismiss

  var body: some View {
    NavigationStack {
      ScrollView {
        RichArtifactCard(link: link, title: title, context: context, expanded: true)
          .padding()
      }
      .navigationTitle(title.isEmpty ? link.fileName : title)
      #if os(iOS)
        .navigationBarTitleDisplayMode(.inline)
      #endif
      .toolbar {
        ToolbarItem(placement: .confirmationAction) {
          Button("Done") { dismiss() }
        }
      }
    }
    #if os(macOS)
      .frame(minWidth: 520, idealWidth: 720, minHeight: 420, idealHeight: 640)
    #endif
  }
}

// MARK: - Images

struct RichImageView: View {
  let alt: String
  let source: RichImageSource
  let link: RichLink?
  let context: RichContext
  @Environment(\.openURL) private var openURL

  var body: some View {
    let content = image
    if let link {
      Button {
        openURL(RichAttributed.url(for: link))
      } label: {
        content
      }
      .buttonStyle(.plain)
      .accessibilityAddTraits(.isLink)
    } else {
      content
    }
  }

  @ViewBuilder
  private var image: some View {
    switch source {
    case .raster(_, let payload):
      if let data = RichImageSource.decode(payload: payload) {
        RichDecodedImage(data: data, alt: alt, maxHeight: 360)
      } else {
        RichImagePlaceholder(alt: alt, detail: "Image data is invalid or too large.")
      }
    case .svg(let text):
      switch RichSVGCache.shared.sanitized(text) {
      case .success(let document):
        RichDrawingView(document: document, title: alt.isEmpty ? "Image" : alt, maxHeight: 360)
      case .failure(let error):
        RichImagePlaceholder(alt: alt, detail: error.localizedDescription)
      }
    case .artifact(let artifact):
      RichArtifactImage(link: artifact, alt: alt, context: context)
        .id(artifact)
    case .remote(let url):
      RichRemoteImage(url: url, alt: alt)
    case .unsupported:
      RichImagePlaceholder(alt: alt, detail: nil)
    }
  }
}

struct RichImagePlaceholder: View {
  let alt: String
  let detail: String?

  var body: some View {
    Label {
      VStack(alignment: .leading, spacing: 2) {
        Text(alt.isEmpty ? "Image" : alt)
        if let detail { Text(detail).font(.caption).foregroundStyle(.secondary) }
      }
    } icon: {
      Image(systemName: "photo")
    }
    .foregroundStyle(.secondary)
  }
}

struct RichDecodedImage: View {
  let data: Data
  let alt: String
  var maxHeight: CGFloat = 360
  @State private var zoomed = false

  var body: some View {
    if let image = RichPlatform.image(data) {
      let size = RichPlatform.pixelSize(data) ?? CGSize(width: 800, height: 600)
      image
        .resizable()
        .interpolation(.high)
        .scaledToFit()
        .frame(maxWidth: max(size.width, 1), maxHeight: maxHeight, alignment: .leading)
        .accessibilityLabel(alt.isEmpty ? "Image" : alt)
        .onTapGesture { zoomed = true }
        .sheet(isPresented: $zoomed) {
          RichImageSheet(image: image, size: size, alt: alt)
        }
    } else {
      RichImagePlaceholder(alt: alt, detail: "The image format isn't supported.")
    }
  }
}

struct RichImageSheet: View {
  let image: Image
  let size: CGSize
  let alt: String
  @Environment(\.dismiss) private var dismiss

  var body: some View {
    NavigationStack {
      ScrollView([.horizontal, .vertical]) {
        image
          .resizable()
          .interpolation(.high)
          .frame(width: size.width, height: size.height)
          .accessibilityLabel(alt.isEmpty ? "Image" : alt)
      }
      .navigationTitle(alt.isEmpty ? "Image" : alt)
      .toolbar {
        ToolbarItem(placement: .confirmationAction) {
          Button("Done") { dismiss() }
        }
      }
    }
    #if os(macOS)
      .frame(minWidth: 480, idealWidth: min(size.width + 40, 1200), minHeight: 360, idealHeight: min(size.height + 80, 900))
    #endif
  }
}

/// `![alt](refact://artifact/…)`: the image itself, loaded lazily and
/// authorized; non-image artifacts fall back to a card.
struct RichArtifactImage: View {
  let link: RichArtifactLink
  let alt: String
  let context: RichContext
  @StateObject private var model: RichArtifactModel

  init(link: RichArtifactLink, alt: String, context: RichContext) {
    self.link = link
    self.alt = alt
    self.context = context
    _model = StateObject(wrappedValue: RichArtifactModel(link: link))
  }

  var body: some View {
    if model.kind == .image || model.kind == .svg {
      Group {
        switch model.preview {
        case .ready(.image(let data)):
          RichDecodedImage(data: data, alt: alt.isEmpty ? link.fileName : alt)
        case .ready(.svg(let document)):
          RichDrawingView(document: document, title: alt.isEmpty ? link.fileName : alt, maxHeight: 360)
        default:
          RichArtifactCard(link: link, title: alt, context: context)
            .id(link)
        }
      }
      .task(id: link) { await model.load(api: context.api) }
    } else {
      RichArtifactCard(link: link, title: alt, context: context)
        .id(link)
    }
  }
}

/// Remote images never load by themselves: the user taps Load, and the bytes
/// come through an ephemeral session without cookies, cache or credentials.
struct RichRemoteImage: View {
  let url: URL
  let alt: String
  @State private var state: Phase = .idle

  enum Phase: Equatable {
    case idle, loading
    case loaded(Data)
    case failed(String)
  }

  var body: some View {
    switch state {
    case .loaded(let data):
      RichDecodedImage(data: data, alt: alt)
    default:
      HStack(spacing: 10) {
        Image(systemName: "photo").foregroundStyle(.secondary).accessibilityHidden(true)
        VStack(alignment: .leading, spacing: 2) {
          Text(alt.isEmpty ? "Remote image" : alt).lineLimit(2)
          Text(failure ?? (url.host(percentEncoded: false) ?? url.absoluteString))
            .font(.caption)
            .foregroundStyle(failure == nil ? AnyShapeStyle(.secondary) : AnyShapeStyle(.orange))
            .lineLimit(2)
        }
        Spacer(minLength: 8)
        if state == .loading {
          ProgressView().controlSize(.small)
        } else {
          Button(failure == nil ? "Load" : "Retry") { load() }
            .buttonStyle(.bordered)
            .dialogControls()
            .accessibilityLabel("Load remote image from \(url.host(percentEncoded: false) ?? "the web")")
        }
        Link(destination: url) {
          Image(systemName: "arrow.up.right.square").actionTarget()
        }
        .help("Open in browser")
        .accessibilityLabel("Open image in browser")
      }
      .padding(10)
      .frame(maxWidth: 560, alignment: .leading)
    }
  }

  private var failure: String? {
    if case .failed(let message) = state { return message }
    return nil
  }

  private func load() {
    state = .loading
    Task {
      do {
        state = .loaded(try await RichRemoteImageLoader.load(url))
      } catch {
        state = .failed(error.localizedDescription)
      }
    }
  }
}

enum RichRemoteImageError: Error, LocalizedError {
  case status(Int), notImage, tooLarge, undecodable, insecure

  var errorDescription: String? {
    switch self {
    case .status(let code): return "The server returned HTTP \(code)."
    case .notImage: return "The address didn't return an image."
    case .tooLarge: return "The image is larger than 10 MB."
    case .undecodable: return "The image format isn't supported."
    case .insecure: return "Use HTTPS for remote images."
    }
  }
}

enum RichRemoteImageLoader {
  private final class NoCredentials: NSObject, URLSessionTaskDelegate {
    func urlSession(
      _ session: URLSession, task: URLSessionTask,
      willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
      completionHandler: @escaping @Sendable (URLRequest?) -> Void
    ) {
      completionHandler(request.url?.scheme?.lowercased() == "https" ? request : nil)
    }

    func urlSession(
      _ session: URLSession, task: URLSessionTask, didReceive challenge: URLAuthenticationChallenge,
      completionHandler: @escaping @Sendable (URLSession.AuthChallengeDisposition, URLCredential?) -> Void
    ) {
      if challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust {
        completionHandler(.performDefaultHandling, nil)
      } else {
        completionHandler(.cancelAuthenticationChallenge, nil)
      }
    }
  }

  static let session: URLSession = {
    let config = URLSessionConfiguration.ephemeral
    config.tlsMinimumSupportedProtocolVersion = .TLSv12
    config.httpCookieStorage = nil
    config.httpShouldSetCookies = false
    config.urlCredentialStorage = nil
    config.urlCache = nil
    config.requestCachePolicy = .reloadIgnoringLocalCacheData
    config.timeoutIntervalForRequest = 20
    config.httpAdditionalHeaders = ["Accept": "image/png,image/jpeg,image/gif,image/webp;q=0.9"]
    return URLSession(configuration: config, delegate: NoCredentials(), delegateQueue: nil)
  }()

  static func load(_ url: URL) async throws -> Data {
    guard url.scheme?.lowercased() == "https" || (url.scheme == "http" && ConnectAddress.isLoopbackHost(url.host ?? "")) else { throw RichRemoteImageError.insecure }
    let (bytes, response) = try await session.bytes(from: url)
    defer { bytes.task.cancel() }
    guard let http = response as? HTTPURLResponse else { throw RichRemoteImageError.notImage }
    guard (200..<300).contains(http.statusCode) else { throw RichRemoteImageError.status(http.statusCode) }
    guard http.mimeType?.lowercased().hasPrefix("image/") == true else { throw RichRemoteImageError.notImage }
    guard http.expectedContentLength <= Int64(RichImageSource.maxInlineBytes) else { throw RichRemoteImageError.tooLarge }
    var data = Data()
    for try await byte in bytes {
      data.append(byte)
      if data.count > RichImageSource.maxInlineBytes { throw RichRemoteImageError.tooLarge }
    }
    guard RichPlatform.image(data) != nil else { throw RichRemoteImageError.undecodable }
    return data
  }
}
#endif
