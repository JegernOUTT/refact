import Foundation

/// What the explorer consumes from the `workspace.files` topic, independent of transport.
enum FilesFeedEvent: Equatable, Sendable {
  /// Complete projection (`FilesTreeListing` or `FilesSearchResults` JSON).
  case snapshot(JSON)
  /// Gap or resync in progress; the last snapshot is stale but still the best data.
  case refreshing
  /// Identity changed or the bus reconnected: drop state now.
  case reset
  /// The projection is unavailable; the stream stays open and may recover.
  case unavailable(code: String, message: String?)
}

@MainActor
protocol FilesLiveSource: AnyObject {
  /// Ends by throwing `FilesFailure` (`.denied` for refused access) when the subscription
  /// terminates; finishes normally only when the bus stops.
  func events(variant: String) -> AsyncThrowingStream<FilesFeedEvent, Error>
  func refresh(variant: String)
}

/// Adapts the shared `EventBus` to `FilesLiveSource`.
@MainActor
final class FilesBusSource: FilesLiveSource {
  let bus: EventBus

  init(bus: EventBus) {
    self.bus = bus
  }

  func events(variant: String) -> AsyncThrowingStream<FilesFeedEvent, Error> {
    let upstream = bus.events(FilesVariant.topic, variant: variant)
    return AsyncThrowingStream { continuation in
      let task = Task { @MainActor in
        do {
          for try await event in upstream {
            if let mapped = Self.map(type: event.type, payload: event.payload) {
              continuation.yield(mapped)
            }
          }
          continuation.finish()
        } catch is CancellationError {
          continuation.finish()
        } catch {
          continuation.finish(throwing: Self.failure(error))
        }
      }
      continuation.onTermination = { _ in task.cancel() }
    }
  }

  func refresh(variant: String) {
    bus.refresh(FilesVariant.topic, variant: variant)
  }

  /// `workspace.files` keyed producers publish whole snapshots only, so `delta` is not expected
  /// and is ignored rather than guessed at.
  nonisolated static func map(type: String, payload: JSON) -> FilesFeedEvent? {
    switch type {
    case "snapshot": return .snapshot(payload)
    case "refreshing": return .refreshing
    case "reset": return .reset
    case "unavailable":
      return .unavailable(
        code: payload["code"].string ?? "unavailable", message: payload["message"].string)
    default: return nil
    }
  }

  nonisolated static func failure(_ error: Error) -> FilesFailure {
    if let denied = error as? BusDenied {
      return FilesFailure(kind: .denied(denied.code), detail: denied.errorDescription)
    }
    return FilesFailure.from(error)
  }
}
