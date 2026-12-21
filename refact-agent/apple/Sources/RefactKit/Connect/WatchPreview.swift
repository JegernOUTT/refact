import Foundation

struct WatchPreviewRequest: Codable, Sendable {
  enum Action: String, Codable { case open, frame, tap, up, down, close }
  static let limit = 48 * 1024
  let session: UUID
  let action: Action
  var sequence = 0
  private let payload: Data?
  var html: String? { payload.flatMap { String(data: $0, encoding: .utf8) } }
  var x: Double?
  var y: Double?

  init(session: UUID, action: Action, sequence: Int = 0, html: String? = nil, x: Double? = nil, y: Double? = nil) {
    self.session = session
    self.action = action
    self.sequence = sequence
    payload = html.map { Data($0.utf8) }
    self.x = x
    self.y = y
  }

  var valid: Bool {
    guard action == .open ? sequence == 0 : sequence > 0 else { return false }
    switch action {
    case .open:
      guard let html, !html.isEmpty, html.utf8.count <= Self.limit else { return false }
      return x == nil && y == nil
    case .tap:
      guard let x, let y, (0..<1).contains(x), (0..<1).contains(y) else { return false }
      return payload == nil
    default: return payload == nil && x == nil && y == nil
    }
  }

  func encoded() throws -> Data {
    guard valid else { throw WatchPreviewIssue.invalid }
    let encoder = PropertyListEncoder()
    encoder.outputFormat = .binary
    let body = try encoder.encode(self)
    guard body.count <= 58 * 1024 else { throw WatchPreviewIssue.tooLarge }
    return body
  }

  static func decode(_ data: Data) -> Self? {
    guard data.count <= 58 * 1024,
      let request = try? PropertyListDecoder().decode(Self.self, from: data), request.valid else { return nil }
    return request
  }
}

struct PreviewSequence {
  private(set) var id: UUID?
  private var last = 0
  private var retired: [UUID] = []

  private mutating func retire(_ session: UUID) {
    if retired.count == 64 { retired.removeFirst() }
    retired.append(session)
  }

  mutating func accept(_ request: WatchPreviewRequest) -> Bool {
    guard request.valid else { return false }
    guard !retired.contains(request.session) else { return false }
    if request.action == .close {
      retire(request.session)
      if id == request.session { id = nil }
      return true
    }
    if request.action == .open {
      guard request.session != id else { return false }
      if let id { retire(id) }
      id = request.session
    } else {
      guard request.session == id, last < Int.max, request.sequence == last + 1 else { return false }
    }
    last = request.sequence
    return true
  }
}

enum WatchPreviewIssue: UInt8, LocalizedError {
  case invalid = 1, unavailable, expired, tooLarge, failed, busy, timedOut, moved

  var errorDescription: String? {
    switch self {
    case .unavailable: return "Keep Refact open on the paired iPhone and try again."
    case .expired: return "The preview ended. Start it again to continue."
    case .tooLarge: return "This preview is too large for the paired connection."
    case .moved: return "Target changed. Tap again."
    case .busy: return "Another preview is updating. Try again."
    case .timedOut: return "The preview timed out."
    case .invalid, .failed: return "Could not draw this preview."
    }
  }
}

#if os(iOS) || os(macOS)
enum WatchPreviewScript {
  static let tap = """
        const px = x * innerWidth, py = y * innerHeight;
        const el = document.elementFromPoint(px,py);
        if(!el || el.closest('a,area,iframe,input[type=file],:disabled,[inert]')) return false;
        const frame = globalThis.watchFrame;
        if (!frame || frame.width !== innerWidth || frame.height !== innerHeight) return false;
        const i = Math.floor(x * frame.cols), j = Math.floor(y * frame.rows);
        if (frame.targets[j * frame.cols + i] !== el) return false;
        const prior = globalThis.watchTargets?.get(el), now = el.getBoundingClientRect();
        if (!prior || px < prior.left || px >= prior.right || py < prior.top || py >= prior.bottom ||
            Math.abs(prior.x-now.x)>1 || Math.abs(prior.y-now.y)>1) return false;
        if (el instanceof HTMLInputElement && el.type === 'range') {
          const r=el.getBoundingClientRect(),lo=Number(el.min||0),hi=Number(el.max||100);
          el.value=lo+(hi-lo)*Math.max(0,Math.min(1,(px-r.left)/Math.max(1,r.width)));
          el.dispatchEvent(new Event('input',{bubbles:true}));el.dispatchEvent(new Event('change',{bubbles:true}));
        } else {
          el.dispatchEvent(new MouseEvent('click',{bubbles:true,cancelable:true,clientX:px,clientY:py,view:window}));
        }
        return true;
        """
  static let capture = """
      if (!document.documentElement || document.documentElement.getAttribute('data-refact-error')) return false;
      const cols = 36, rows = 38, targets = [];
      for (let j=0; j<rows; j++) {
        for (let i=0; i<cols; i++) {
          targets.push(document.elementFromPoint((i+0.5)*innerWidth/cols, (j+0.5)*innerHeight/rows));
        }
      }
      globalThis.watchFrame = {cols, rows, targets, width: innerWidth, height: innerHeight};
      globalThis.watchTargets = new WeakMap();
      for (const el of new Set(targets)) {
        if (el) watchTargets.set(el, el.getBoundingClientRect());
      }
      return true;
      """
}
#endif

#if os(iOS)
import WebKit
import UIKit

@MainActor final class PhonePreviewRenderer {
  static let shared = PhonePreviewRenderer()
  private var page: (id: UUID, web: RichSandboxWebView, coordinator: RichWebCoordinator)?
  private var expiry: Task<Void, Never>?
  private var order = PreviewSequence()
  private var operation: UUID?
  private var failed = false

  func stop() {
    operation = nil
    expiry?.cancel()
    expiry = nil
    if let page {
      page.coordinator.stop()
      page.web.stopLoading()
      page.web.navigationDelegate = nil
      page.web.uiDelegate = nil
    }
    page = nil
  }

  private func renew(_ id: UUID) {
    expiry?.cancel()
    expiry = Task { [weak self] in
      do { try await Task.sleep(for: .seconds(12)) } catch { return }
      if self?.page?.id == id { self?.stop() }
    }
  }

  func respond(_ data: Data) async -> Data {
    do {
      guard let request = WatchPreviewRequest.decode(data) else { throw WatchPreviewIssue.invalid }
      return try await render(request)
    } catch let error as WatchPreviewIssue {
      return Data([error.rawValue])
    } catch {
      return Data([WatchPreviewIssue.failed.rawValue])
    }
  }

  private func render(_ request: WatchPreviewRequest) async throws -> Data {
    let id = request.session
    if request.action == .close {
      if order.accept(request), page?.id == id { stop() }
      return Data()
    }
    guard UIApplication.shared.applicationState == .active else { throw WatchPreviewIssue.unavailable }
    guard operation == nil else { throw WatchPreviewIssue.busy }
    guard order.accept(request) else { throw WatchPreviewIssue.expired }
    if request.action == .open { stop() }
    operation = id
    defer { if operation == id { operation = nil } }
    if let html = request.html {
      failed = false
      let web = RichWebFactory.webView(mode: .interactive)
      web.frame = CGRect(x: 0, y: 0, width: 210, height: 224)
      web.overrideUserInterfaceStyle = .dark
      web.backgroundColor = .black
      let coordinator = RichWebCoordinator()
      coordinator.onStatus = { [weak self, weak web] status in
        guard let web, self?.page?.web === web else { return }
        if status.terminated || status.error != nil { self?.failed = true }
      }
      coordinator.continuous = false
      coordinator.measures = false
      web.navigationDelegate = coordinator
      web.uiDelegate = coordinator
      page = (id, web, coordinator)
      renew(id)
      coordinator.load(RichSandboxDocument.interactive(html), key: id.uuidString, into: web)
      for _ in 0..<60 {
        try await Task.sleep(for: .milliseconds(50))
        guard page?.web === web else { throw WatchPreviewIssue.expired }
        if !web.isLoading && web.url != nil { break }
      }
      guard !web.isLoading, web.url != nil else { stop(); throw WatchPreviewIssue.timedOut }
    }
    guard let page, page.id == id else { throw WatchPreviewIssue.expired }
    let web = page.web
    renew(id)
    if let x = request.x, let y = request.y {
      let tapped = try await web.callAsyncJavaScript(WatchPreviewScript.tap, arguments: ["x": x, "y": y], in: nil, contentWorld: RichWebCoordinator.world)
      guard tapped as? Bool == true else { throw WatchPreviewIssue.moved }
    } else if request.action == .up || request.action == .down {
      _ = try await web.callAsyncJavaScript("window.scrollBy(0,d * innerHeight * 0.8)",
        arguments: ["d": request.action == .up ? -1 : 1], in: nil, contentWorld: RichWebCoordinator.world)
    }
    if request.action != .frame { try await Task.sleep(for: .milliseconds(90)) }
    guard self.page?.web === web else { throw WatchPreviewIssue.expired }
    guard !failed else { stop(); throw WatchPreviewIssue.failed }
    let healthy = try await web.callAsyncJavaScript(WatchPreviewScript.capture, arguments: [:], in: nil, contentWorld: RichWebCoordinator.world)
    guard self.page?.web === web else { throw WatchPreviewIssue.expired }
    guard healthy as? Bool == true else { stop(); throw WatchPreviewIssue.failed }
    let config = WKSnapshotConfiguration()
    config.snapshotWidth = 210
    let image = try await web.takeSnapshot(configuration: config)
    guard self.page?.web === web, UIApplication.shared.applicationState == .active else { throw WatchPreviewIssue.expired }
    guard !failed else { stop(); throw WatchPreviewIssue.failed }
    let format = UIGraphicsImageRendererFormat()
    format.scale = 1
    format.opaque = true
    let size = CGSize(width: 420, height: 448)
    let raster = UIGraphicsImageRenderer(size: size, format: format).image { ctx in
      UIColor.black.setFill()
      ctx.fill(CGRect(origin: .zero, size: size))
      image.draw(in: CGRect(origin: .zero, size: size))
    }
    for quality: CGFloat in [0.85, 0.58, 0.32] {
      if let data = raster.jpegData(compressionQuality: quality), data.count <= WatchPreviewRequest.limit { return data }
    }
    throw WatchPreviewIssue.tooLarge
  }
}
#endif

#if os(watchOS)
import WatchConnectivity

@MainActor final class WatchPreviewChannel {
  private let id = UUID()
  private var sequence = 0
  private var closed = false

  private var peer: WCSession? {
    guard WCSession.isSupported() else { return nil }
    let session = WCSession.default
    guard session.activationState == .activated, session.isCompanionAppInstalled, session.isReachable else { return nil }
    return session
  }

  func close() {
    guard !closed else { return }
    closed = true
    guard sequence > 0, let peer,
      let body = try? WatchPreviewRequest(session: id, action: .close, sequence: sequence).encoded() else { return }
    peer.sendMessageData(body, replyHandler: { _ in }, errorHandler: nil)
  }

  func send(_ action: WatchPreviewRequest.Action, html: String? = nil, x: Double? = nil, y: Double? = nil) async throws -> Data {
    try Task.checkCancellation()
    guard !closed else { throw WatchPreviewIssue.expired }
    guard let peer else { throw WatchPreviewIssue.unavailable }
    let body = try WatchPreviewRequest(session: id, action: action, sequence: sequence, html: html, x: x, y: y).encoded()
    sequence += 1
    let (stream, reply) = AsyncThrowingStream<Data, Error>.makeStream()
    let deadline = Task {
      do { try await Task.sleep(for: .seconds(8)) } catch { return }
      reply.finish(throwing: WatchPreviewIssue.timedOut)
    }
    defer { deadline.cancel(); reply.finish() }
    peer.sendMessageData(body, replyHandler: { bytes in
      reply.yield(bytes)
      reply.finish()
    }, errorHandler: { _ in reply.finish(throwing: WatchPreviewIssue.unavailable) })
    for try await bytes in stream {
      try Task.checkCancellation()
      guard !closed else { throw WatchPreviewIssue.expired }
      if bytes.count == 1 { throw WatchPreviewIssue(rawValue: bytes[0]) ?? .invalid }
      guard (2...WatchPreviewRequest.limit).contains(bytes.count) else { throw WatchPreviewIssue.invalid }
      return bytes
    }
    throw CancellationError()
  }
}
#endif
