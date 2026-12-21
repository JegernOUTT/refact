import Foundation
import Testing

@testable import RefactKit

/// Records `v1/files/*` calls and answers them from a handler.
final class FilesScriptedTransport: FilesTransport, @unchecked Sendable {
  struct Call: Equatable {
    var path: String
    var method: String
    var query: [String: String]
    var body: JSON?
  }

  private let lock = NSLock()
  private var recorded: [Call] = []
  private let handler: @Sendable (Call) async throws -> JSON

  init(handler: @escaping @Sendable (Call) async throws -> JSON) {
    self.handler = handler
  }

  var calls: [Call] {
    lock.withLock { recorded }
  }

  func json(_ path: String, method: String, query: [String: String], body: JSON?) async throws
    -> JSON
  {
    let call = Call(path: path, method: method, query: query, body: body)
    lock.withLock { recorded.append(call) }
    return try await handler(call)
  }
}

/// A `FilesLiveSource` whose streams are driven by the test.
@MainActor
final class FilesScriptedLive: FilesLiveSource {
  private(set) var continuations: [String: AsyncThrowingStream<FilesFeedEvent, Error>.Continuation] = [:]
  private(set) var subscribed: [String] = []
  private(set) var refreshed: [String] = []
  private(set) var terminated: [String] = []

  func events(variant: String) -> AsyncThrowingStream<FilesFeedEvent, Error> {
    let (stream, continuation) = AsyncThrowingStream<FilesFeedEvent, Error>.makeStream()
    continuations[variant] = continuation
    subscribed.append(variant)
    continuation.onTermination = { [weak self] _ in
      Task { @MainActor in self?.terminated.append(variant) }
    }
    return stream
  }

  func refresh(variant: String) {
    refreshed.append(variant)
  }

  func send(_ variant: String?, _ event: FilesFeedEvent) {
    guard let variant else {
      Issue.record("missing variant")
      return
    }
    continuations[variant]?.yield(event)
  }

  func fail(_ variant: String?, _ error: Error) {
    guard let variant else { return }
    continuations[variant]?.finish(throwing: error)
  }
}

enum FilesFixtures {
  static func zone(_ name: String = "normal") -> JSON {
    .object(["name": .string(name), "send_to": .array([.string("*")])])
  }

  static func entry(
    _ path: String, kind: String = "file", size: Double? = 10, ignored: Bool = false,
    zone zoneName: String = "normal"
  ) -> JSON {
    let name = String(path.split(separator: "/").last ?? "")
    return .object([
      "name": .string(name), "path": .string(path), "kind": .string(kind),
      "size": size.map(JSON.number) ?? .null, "ignored": .bool(ignored),
      "privacy_zone": zone(zoneName),
    ])
  }

  static func listing(_ path: String, _ entries: [JSON], truncated: Bool = false) -> JSON {
    .object(["path": .string(path), "entries": .array(entries), "truncated": .bool(truncated)])
  }

  static func file(
    _ path: String, content: String = "let x = 1\n", size: Double? = nil, canEdit: Bool? = true,
    mtime: Double = 1_700_000_000_123, digest: String = "0123456789abcdef0123456789abcdef",
    language: String? = "swift"
  ) -> JSON {
    var object: [String: JSON] = [
      "path": .string(path), "content": .string(content),
      "language": language.map(JSON.string) ?? .null,
      "size": .number(size ?? Double(content.utf8.count)), "truncated": .bool(false),
      "line_start": .null, "line_end": .null, "mtime_ms": .number(mtime), "digest": .string(digest),
      "image_mime": .null, "image_data": .null,
    ]
    if let canEdit { object["can_edit"] = .bool(canEdit) }
    return .object(object)
  }

  static func httpFailure(_ status: Int, detail: String) -> HTTPFailure {
    HTTPFailure(status: status, body: Data("{\"detail\":\(FilesVariant.quoted(detail))}".utf8))
  }
}

/// Lets main-actor subscription tasks run until `condition` holds.
@MainActor
func filesEventually(_ condition: () -> Bool, sourceLocation: SourceLocation = #_sourceLocation)
  async
{
  for _ in 0..<400 {
    if condition() { return }
    await Task.yield()
    try? await Task.sleep(for: .milliseconds(1))
  }
  Issue.record("condition not met in time", sourceLocation: sourceLocation)
}
