import Foundation
#if canImport(UniformTypeIdentifiers)
  import UniformTypeIdentifiers
#endif

/// Incremental `text/event-stream` decoder for the shell channel (`SseDecoder`): CR/LF/CRLF split
/// anywhere, comments skipped, `data` lines joined, records bounded at 16 MiB.
struct ShellSSEParser {
  private var line: [UInt8] = []
  private var data: [String] = []
  private var dataBytes = 0
  private var skipLF = false

  mutating func push(_ byte: UInt8) throws -> String? {
    if skipLF {
      skipLF = false
      if byte == 10 { return nil }
    }
    if byte == 10 || byte == 13 {
      skipLF = byte == 13
      return try endLine()
    }
    guard line.count <= BrowserShellWire.maxEventBytes else { throw ShellStreamError.malformed("A browser event exceeded the size limit") }
    line.append(byte)
    return nil
  }

  mutating func push<S: Sequence>(_ bytes: S) throws -> [String] where S.Element == UInt8 {
    var records: [String] = []
    for byte in bytes {
      if let record = try push(byte) { records.append(record) }
    }
    return records
  }

  private mutating func endLine() throws -> String? {
    defer { line.removeAll(keepingCapacity: true) }
    if line.isEmpty {
      defer {
        data = []
        dataBytes = 0
      }
      return data.isEmpty ? nil : data.joined(separator: "\n")
    }
    if line.first == 58 { return nil }
    let colon = line.firstIndex(of: 58)
    let field = String(decoding: line[..<(colon ?? line.endIndex)], as: UTF8.self)
    guard field == "data" else { return nil }
    var start = colon.map { line.index(after: $0) } ?? line.endIndex
    if start < line.endIndex && line[start] == 32 { start = line.index(after: start) }
    dataBytes += line.endIndex - start + (data.isEmpty ? 0 : 1)
    guard dataBytes <= BrowserShellWire.maxEventBytes else {
      throw ShellStreamError.malformed("A browser event exceeded the size limit")
    }
    data.append(String(decoding: line[start...], as: UTF8.self))
    return nil
  }
}

enum ShellStreamError: Error, Equatable, Sendable {
  /// A malformed stream: reconnecting needs a fresh snapshot.
  case malformed(String)
  case refused(status: Int, code: String?, detail: String)
  case failed(String)

  var message: String {
    switch self {
    case .malformed(let detail), .failed(let detail): return detail
    case .refused(_, _, let detail): return detail
    }
  }

  /// 403, 422 and 429 cannot succeed by retrying.
  var permanent: Bool {
    if case .refused(let status, _, _) = self { return BrowserShellWire.permanentStatuses.contains(status) }
    return false
  }
}

enum ShellStreamEnd: Equatable, Sendable { case terminal, eof, resync }

struct ShellUploadProgress: Equatable, Sendable {
  var chooserID: String
  var sentBytes: Int
  var totalBytes: Int
  var committing = false
  var fraction: Double { totalBytes > 0 ? min(1, Double(sentBytes) / Double(totalBytes)) : 1 }
}

enum BrowserShellUpload {
  /// Content types a native picker may offer for a chooser's `accept` list; any file when nothing maps.
  #if canImport(UniformTypeIdentifiers)
    static func contentTypes(accept: [String]) -> [UTType] {
      var types: [UTType] = []
      for raw in accept {
        let item = raw.trimmingCharacters(in: .whitespaces).lowercased()
        var type: UTType?
        if item.hasPrefix(".") {
          type = UTType(filenameExtension: String(item.dropFirst()))
        } else if item.hasSuffix("/*") {
          switch item {
          case "image/*": type = .image
          case "video/*": type = .movie
          case "audio/*": type = .audio
          case "text/*": type = .text
          default: type = nil
          }
        } else if item.contains("/") {
          type = UTType(mimeType: item)
        }
        if let type, !type.isDynamic, !types.contains(type) { types.append(type) }
      }
      return types.isEmpty ? [.item] : types
    }

    static func mime(for url: URL) -> String? {
      UTType(filenameExtension: url.pathExtension)?.preferredMIMEType
    }
  #else
    static func mime(for url: URL) -> String? { nil }
  #endif

  /// Validates a picked file set against the chooser; nil when acceptable, otherwise a user message.
  static func refusal(for chooser: ShellChooser, count: Int) -> String? {
    if chooser.directory { return "Folder uploads are not available in this app" }
    if count == 0 { return "Choose at least one file" }
    if !chooser.multiple && count > 1 { return "This page accepts a single file" }
    return nil
  }
}

/// The browser shell: one `events/subscribe` channel and the user's answers to page prompts, file
/// choosers, downloads and find. Every answer is fenced by runtime, tab and the prompt id the user saw,
/// and replies landing after a restart (a new generation) are dropped. Nothing is answered or read
/// from disk without an explicit user action.
@MainActor
final class BrowserShellController: ObservableObject {
  enum Health: String, Sendable { case connecting, live, resyncing, down }

  @Published private(set) var state = BrowserShellState()
  @Published private(set) var health: Health = .down
  @Published private(set) var channelError: String?
  @Published private(set) var halted = false
  @Published private(set) var actionError: String?
  @Published private(set) var pending: Set<String> = []
  @Published private(set) var answered: Set<String> = []
  @Published private(set) var follower = ShellAgentFollower()
  @Published private(set) var findLatest: [BrowserFence: Int] = [:]
  @Published private(set) var findReplies: [BrowserFence: ShellFindState] = [:]
  @Published private(set) var upload: ShellUploadProgress?

  let api: APIClient
  let permitted: Bool
  var onFollow: ((String) -> Void)?
  var now: () -> Date = Date.init

  private(set) var generation = 0
  private var loop: Task<Void, Never>?
  private var channelOpen = false
  private var openedAt: Date?

  init(api: APIClient, permitted: Bool) {
    self.api = api
    self.permitted = permitted
  }

  // MARK: Channel

  var running: Bool { loop != nil }

  func start() {
    guard permitted, loop == nil, !halted else { return }
    let token = generation
    loop = Task { [weak self] in await self?.run(token) }
  }

  func stop() {
    loop?.cancel()
    loop = nil
    generation += 1
    channelOpen = false
    state.reset()
    pending = []
    answered = []
    findLatest = [:]
    findReplies = [:]
    upload = nil
    refreshHealth()
  }

  func retry() {
    halted = false
    channelError = nil
    if loop == nil { start() }
  }

  private func refreshHealth() {
    health =
      loop == nil || halted
      ? .down
      : state.resync ? .resyncing : channelOpen && state.position != nil && !state.awaitingSnapshot ? .live : .connecting
  }

  private func run(_ token: Int) async {
    var failures = 0
    while !Task.isCancelled, token == generation {
      let resume = state.resume
      channelOpen = false
      refreshHealth()
      openedAt = nil
      do {
        let end = try await Self.stream(
          api: api, body: resume?.resumeBody ?? .object([:]),
          onOpen: { [weak self] in await self?.opened(token, snapshotRequired: resume == nil) },
          onEnvelope: { [weak self] envelope in await self?.receive([envelope], token: token) ?? false })
        guard token == generation, !Task.isCancelled else { return }
        channelOpen = false
        if end == .eof {
          channelError = "The browser event stream ended"
        } else {
          failures = 0
          channelError = nil
          continue
        }
      } catch is CancellationError {
        return
      } catch {
        guard token == generation, !Task.isCancelled else { return }
        channelOpen = false
        let failure = error as? ShellStreamError ?? .failed(Self.describe(error))
        if failure.permanent {
          halted = true
          channelError = failure.message
          loop = nil
          refreshHealth()
          return
        }
        if case .malformed = failure { state.resync = true }
        channelError = failure.message
      }
      if let openedAt, now().timeIntervalSince(openedAt) >= BrowserShellWire.healthyStreamSeconds { failures = 0 }
      refreshHealth()
      let delay = BrowserShellWire.backoff(failures: failures)
      failures += 1
      try? await Task.sleep(nanoseconds: UInt64(delay * 1_000_000_000))
    }
  }

  private static func describe(_ error: Error) -> String {
    if let url = error as? URLError, url.code == .timedOut { return "The browser event stream timed out" }
    return (error as? LocalizedError)?.errorDescription ?? "The browser event stream failed"
  }

  private func opened(_ token: Int, snapshotRequired: Bool) {
    guard token == generation else { return }
    channelOpen = true
    openedAt = now()
    state.awaitingSnapshot = snapshotRequired
    channelError = nil
    refreshHealth()
  }

  /// Applies a batch; false asks the stream to reconnect for a snapshot.
  @discardableResult
  func receive(_ envelopes: [ShellEnvelope], token: Int? = nil) -> Bool {
    guard token == nil || token == generation else { return false }
    let before = state.runtime?.runtimeID
    let applied = state.apply(envelopes)
    if state.runtime?.runtimeID != before {
      findLatest = [:]
      findReplies = [:]
      answered = []
    }
    if let tab = follower.move(after: applied, state: state, now: now()) { onFollow?(tab) }
    refreshHealth()
    return !state.resync
  }

  nonisolated static func stream(
    api: APIClient, body: JSON, onOpen: @escaping @Sendable () async -> Void,
    onEnvelope: @escaping @Sendable (ShellEnvelope) async -> Bool
  ) async throws -> ShellStreamEnd {
    var request = try api.request(BrowserShellWire.events, method: "POST", body: body)
    request.setValue("text/event-stream", forHTTPHeaderField: "Accept")
    request.cachePolicy = .reloadIgnoringLocalAndRemoteCacheData
    request.timeoutInterval = BrowserShellWire.keepaliveSeconds
    let (bytes, response) = try await api.session.bytes(for: request)
    defer { bytes.task.cancel() }
    guard let http = response as? HTTPURLResponse else { throw ShellStreamError.failed("The browser event stream is empty") }
    guard (200..<300).contains(http.statusCode) else {
      var body = Data()
      for try await byte in bytes.prefix(16384) { body.append(byte) }
      throw refusal(status: http.statusCode, body: body)
    }
    guard HTTPBusTransport.isEventStream(http.value(forHTTPHeaderField: "Content-Type")) else {
      throw ShellStreamError.failed("The browser event stream has an unexpected type")
    }
    await onOpen()
    var parser = ShellSSEParser()
    for try await byte in bytes {
      guard let record = try parser.push(byte) else { continue }
      guard let raw = try? JSONDecoder().decode(JSON.self, from: Data(record.utf8)) else {
        throw ShellStreamError.malformed("A browser event is not valid JSON")
      }
      guard let envelope = ShellEnvelope(json: raw) else { throw ShellStreamError.malformed("A browser event is malformed") }
      let keep = await onEnvelope(envelope)
      if envelope.event.isTerminal { return .terminal }
      if !keep { return .resync }
    }
    try Task.checkCancellation()
    return .eof
  }

  nonisolated static func refusal(status: Int, body: Data) -> ShellStreamError {
    let json = (try? JSONDecoder().decode(JSON.self, from: body)) ?? .null
    let detail = json["detail"].string.flatMap { $0.isEmpty ? nil : $0 } ?? "Browser event subscription failed (\(status))"
    return .refused(status: status, code: json["code"].string, detail: detail)
  }

  // MARK: Scope

  func runtime(_ id: String?) -> ShellRuntimeState? {
    guard let id, let runtime = state.runtime, runtime.runtimeID == id else { return nil }
    return runtime
  }

  func tab(_ fence: BrowserFence?) -> ShellTabState? {
    guard let fence else { return nil }
    return state.tab(runtimeID: fence.runtimeID, tabID: fence.tabID)
  }

  func dialog(_ fence: BrowserFence?) -> ShellDialog? {
    tab(fence)?.dialog.flatMap { answered.contains("dialog:" + $0.id) ? nil : $0 }
  }

  func auth(_ fence: BrowserFence?) -> ShellAuthChallenge? {
    tab(fence)?.auth.flatMap { answered.contains("auth:" + $0.id) ? nil : $0 }
  }

  func chooser(_ fence: BrowserFence?) -> ShellChooser? {
    tab(fence)?.chooser.flatMap { answered.contains("chooser:" + $0.id) ? nil : $0 }
  }

  /// The working agent batch on this tab, if any.
  func activity(_ fence: BrowserFence?) -> ShellAgentActivity? {
    guard let fence, let entry = runtime(fence.runtimeID)?.activity[fence.tabID], entry.phase != .end else { return nil }
    return entry
  }

  func dismissError() { actionError = nil }

  private func post(_ path: String, _ body: [String: JSON], fence: BrowserFence? = nil) async throws -> JSON {
    let token = generation
    var body = body
    if let fence {
      body["runtime_id"] = .string(fence.runtimeID)
      body["tab_id"] = .string(fence.tabID)
    }
    let json: JSON
    do {
      json = try await api.json(path, method: "POST", body: .object(body))
    } catch {
      guard token == generation else { throw BrowserShellFailure.scopeChanged }
      throw BrowserShellFailure(error)
    }
    guard token == generation else { throw BrowserShellFailure.scopeChanged }
    return json
  }

  /// Runs one prompt answer; stale prompts stay quiet (the channel closes them), other failures show.
  private func answer(_ key: String, _ work: () async throws -> Void) async -> Bool {
    guard !pending.contains(key) else { return false }
    pending.insert(key)
    defer { pending.remove(key) }
    actionError = nil
    do {
      try await work()
      answered.insert(key)
      return true
    } catch is CancellationError {
      return false
    } catch {
      let failure = BrowserShellFailure(error)
      if failure.isPromptGone || failure.code == BrowserShellFailure.scopeChanged.code {
        answered.insert(key)
      } else {
        actionError = failure.message
      }
      return false
    }
  }

  // MARK: Dialogs and auth

  /// `dialog/respond` for the dialog the user saw on that tab. A prompt sends its edited text.
  @discardableResult
  func respond(to dialog: ShellDialog, on fence: BrowserFence, accept: Bool, promptText: String? = nil, suppress: Bool = false)
    async -> Bool
  {
    guard tab(fence)?.dialog?.id == dialog.id else { return false }
    var body: [String: JSON] = ["dialog_id": .string(dialog.id), "accept": .bool(accept)]
    if dialog.kind == .prompt && accept { body["prompt_text"] = .string(promptText ?? dialog.defaultPrompt) }
    if suppress && dialog.kind != .beforeunload { body["suppress_further"] = .bool(true) }
    return await answer("dialog:" + dialog.id) {
      _ = try await post(BrowserShellWire.dialogRespond, body, fence: fence)
    }
  }

  /// `auth/respond` with credentials the user typed; they are sent once and never kept.
  @discardableResult
  func provideCredentials(for challenge: ShellAuthChallenge, on fence: BrowserFence, username: String, password: String)
    async -> Bool
  {
    guard tab(fence)?.auth?.id == challenge.id else { return false }
    return await answer("auth:" + challenge.id) {
      _ = try await post(
        BrowserShellWire.authRespond,
        [
          "auth_id": .string(challenge.id), "action": .string("provide"), "username": .string(username),
          "password": .string(password),
        ], fence: fence)
    }
  }

  @discardableResult
  func cancelAuth(_ challenge: ShellAuthChallenge, on fence: BrowserFence) async -> Bool {
    guard tab(fence)?.auth?.id == challenge.id else { return false }
    return await answer("auth:" + challenge.id) {
      _ = try await post(
        BrowserShellWire.authRespond, ["auth_id": .string(challenge.id), "action": .string("cancel")], fence: fence)
    }
  }

  // MARK: File chooser

  @discardableResult
  func cancelChooser(_ chooser: ShellChooser, on fence: BrowserFence) async -> Bool {
    guard tab(fence)?.chooser?.id == chooser.id else { return false }
    return await answer("chooser:" + chooser.id) {
      _ = try await post(BrowserShellWire.chooserCancel, ["chooser_id": .string(chooser.id)], fence: fence)
    }
  }

  /// Uploads files the user picked for this chooser (`uploads/begin`, `uploads/chunk`, `uploads/commit`).
  @discardableResult
  func upload(_ urls: [URL], to chooser: ShellChooser, on fence: BrowserFence) async -> Bool {
    guard tab(fence)?.chooser?.id == chooser.id else { return false }
    if let refusal = BrowserShellUpload.refusal(for: chooser, count: urls.count) {
      actionError = refusal
      return false
    }
    let scoped = urls.map { ($0, $0.startAccessingSecurityScopedResource()) }
    defer { for (url, granted) in scoped where granted { url.stopAccessingSecurityScopedResource() } }
    return await answer("chooser:" + chooser.id) {
      var meta: [JSON] = []
      var sizes: [Int] = []
      for url in urls {
        let size = try url.resourceValues(forKeys: [.fileSizeKey, .isRegularFileKey])
        guard size.isRegularFile == true, let bytes = size.fileSize else {
          throw BrowserShellFailure(
            status: nil, code: nil, holder: nil, detail: "\(url.lastPathComponent) is not a file", data: .null)
        }
        var entry: [String: JSON] = ["name": .string(url.lastPathComponent), "size": .number(Double(bytes))]
        if let mime = BrowserShellUpload.mime(for: url) { entry["type"] = .string(mime) }
        meta.append(.object(entry))
        sizes.append(bytes)
      }
      let reply = try await post(
        BrowserShellWire.uploadsBegin, ["chooser_id": .string(chooser.id), "files": .array(meta)], fence: fence)
      guard let uploadID = reply["upload_id"].string, !uploadID.isEmpty,
        let chunk = BrowserWire.nonnegativeInteger(reply["chunk_bytes"]), chunk > 0
      else { throw BrowserShellFailure(status: nil, code: nil, holder: nil, detail: "Unexpected upload response", data: reply) }
      let total = sizes.reduce(0, +)
      upload = ShellUploadProgress(chooserID: chooser.id, sentBytes: 0, totalBytes: total)
      defer { upload = nil }
      do {
        var before = 0
        for (index, url) in urls.enumerated() {
          try await sendFile(url, size: sizes[index], index: index, uploadID: uploadID, chunk: chunk) { sent in
            self.upload?.sentBytes = before + sent
          }
          before += sizes[index]
        }
      } catch {
        _ = try? await post(BrowserShellWire.uploadsAbort, ["upload_id": .string(uploadID)])
        throw error
      }
      upload?.committing = true
      _ = try await post(BrowserShellWire.uploadsCommit, ["upload_id": .string(uploadID)])
    }
  }

  private func sendFile(
    _ url: URL, size: Int, index: Int, uploadID: String, chunk: Int, report: (Int) -> Void
  ) async throws {
    let handle = try FileHandle(forReadingFrom: url)
    defer { try? handle.close() }
    var offset = 0
    var resyncs = 0
    repeat {
      try Task.checkCancellation()
      try handle.seek(toOffset: UInt64(offset))
      let data = try handle.read(upToCount: min(chunk, size - offset)) ?? Data()
      let end = offset + data.count
      do {
        let received = try await sendChunk(data, uploadID: uploadID, index: index, offset: offset)
        if end > offset && received <= offset || received > size {
          throw BrowserShellFailure(status: nil, code: nil, holder: nil, detail: "Unexpected upload response", data: .null)
        }
        offset = received
      } catch let failure as BrowserShellFailure {
        guard let expected = failure.expectedOffset, expected <= size, expected != offset, resyncs < 3 else { throw failure }
        resyncs += 1
        offset = expected
      }
      report(offset)
    } while offset < size
  }

  private func sendChunk(_ data: Data, uploadID: String, index: Int, offset: Int) async throws -> Int {
    let token = generation
    var request = try api.request(
      BrowserShellWire.uploadsChunk, method: "POST",
      query: ["upload_id": uploadID, "index": String(index), "offset": String(offset)])
    request.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
    request.httpBody = data
    let (body, response) = try await api.session.data(for: request)
    guard token == generation else { throw BrowserShellFailure.scopeChanged }
    guard let http = response as? HTTPURLResponse else { throw ClientIssue.payload }
    guard (200..<300).contains(http.statusCode) else {
      throw BrowserShellFailure(HTTPFailure(status: http.statusCode, body: body))
    }
    let json = (try? JSONDecoder().decode(JSON.self, from: body)) ?? .null
    guard let received = BrowserWire.nonnegativeInteger(json["received_bytes"]) else {
      throw BrowserShellFailure(status: nil, code: nil, holder: nil, detail: "Unexpected upload response", data: json)
    }
    return received
  }

  // MARK: Downloads

  func downloads(_ runtimeID: String?) -> [ShellDownload] { runtime(runtimeID)?.orderedDownloads ?? [] }

  func cancelDownload(_ download: ShellDownload) async {
    await downloadAction(BrowserShellWire.downloadsCancel, download)
  }

  func removeDownload(_ download: ShellDownload) async {
    await downloadAction(BrowserShellWire.downloadsRemove, download)
  }

  private func downloadAction(_ path: String, _ download: ShellDownload) async {
    let key = "download:" + download.id
    guard !pending.contains(key) else { return }
    pending.insert(key)
    defer { pending.remove(key) }
    actionError = nil
    do {
      _ = try await post(path, ["download_id": .string(download.id)])
    } catch {
      let failure = BrowserShellFailure(error)
      if failure.code != BrowserShellFailure.scopeChanged.code { actionError = failure.message }
    }
  }

  /// The bytes of a finished download, fetched only when the user asks to save it.
  func downloadContent(_ download: ShellDownload) async throws -> Data {
    guard download.state == .completed, download.available else {
      throw BrowserShellFailure(status: nil, code: nil, holder: nil, detail: "This download is not available", data: .null)
    }
    let token = generation
    let key = "download:" + download.id
    pending.insert(key)
    defer { pending.remove(key) }
    do {
      let data = try await api.data(BrowserShellWire.downloadsContent, query: ["download_id": download.id])
      guard token == generation else { throw BrowserShellFailure.scopeChanged }
      return data
    } catch let failure as BrowserShellFailure {
      throw failure
    } catch {
      throw BrowserShellFailure(error)
    }
  }

  func reportError(_ message: String) { actionError = message }

  // MARK: Find

  enum FindAction: String, Sendable { case find, next, prev, clear }

  /// The counts of the latest find request on this tab, from its reply or the event channel.
  func findResult(_ fence: BrowserFence?) -> ShellFindState? {
    guard let fence, let latest = findLatest[fence] else { return nil }
    let live = state.find(runtimeID: fence.runtimeID, tabID: fence.tabID)
    if let live, live.findSeq == latest { return live }
    if let reply = findReplies[fence], reply.findSeq == latest { return reply }
    return nil
  }

  func find(_ query: String, on fence: BrowserFence, matchCase: Bool = false, wholeWord: Bool = false, action: FindAction = .find)
    async
  {
    guard tab(fence) != nil else { return }
    let live = state.find(runtimeID: fence.runtimeID, tabID: fence.tabID)?.findSeq ?? 0
    let seq = max(findLatest[fence] ?? 0, live) + 1
    findLatest[fence] = seq
    do {
      let reply = try await post(
        BrowserShellWire.find,
        [
          "query": .string(action == .clear ? "" : query), "match_case": .bool(matchCase), "whole_word": .bool(wholeWord),
          "action": .string(action.rawValue), "find_seq": .number(Double(seq)),
        ], fence: fence)
      guard let result = ShellFindState(json: reply) else {
        throw BrowserShellFailure(status: nil, code: nil, holder: nil, detail: "Unexpected find response", data: reply)
      }
      if result.findSeq == seq, findLatest[fence] == seq { findReplies[fence] = result }
    } catch {
      let failure = BrowserShellFailure(error)
      if failure.code != BrowserShellFailure.scopeChanged.code, findLatest[fence] == seq { actionError = failure.message }
    }
  }

  func endFind(on fence: BrowserFence) async {
    guard findLatest[fence] != nil else { return }
    await find("", on: fence, action: .clear)
    findLatest[fence] = nil
    findReplies[fence] = nil
  }

  // MARK: Follow agent

  func setFollow(_ enabled: Bool, chatID: String? = nil) {
    follower.enabled = enabled
    follower.chatID = chatID
    follower.pausedUntil = nil
    guard enabled, let targets = state.runtime?.agentTargets else { return }
    let mine = targets.filter { target in chatID.map { target.activity.follows(chat: $0) } ?? true }
    if let target = mine.last { onFollow?(target.tabID) }
  }

  /// The user picked a tab: following waits a moment so it does not fight the user.
  func userSelectedTab() { follower.pause(at: now()) }
}
