import Foundation
import SwiftUI

// User-reviewable app context staging (features/Apps/appsSlice.ts,
// components/ChatForm/appContext.ts and AppContextTray.tsx). Contexts are
// server-issued tickets from `context_stage`; a send carries only their ids as
// `app_context_ids`. The store is owned by the integrator per client session and
// injected with `.environment(\.appContextStaging, …)`; without it, apps get an
// explicit "unsupported" error instead of silently staging anything.

struct StagedAppContext: Identifiable, Equatable, Sendable {
  let id: String
  let appID: String
  let bindingID: String
  let revision: String
  let title: String
  let text: String
  let viewID: String?
  let capturedAt: String?

  var json: JSON {
    var fields: [String: JSON] = [
      "id": .string(id), "app_id": .string(appID), "binding_id": .string(bindingID),
      "revision": .string(revision), "title": .string(title), "text": .string(text),
    ]
    if let viewID { fields["view_id"] = .string(viewID) }
    if let capturedAt { fields["captured_at"] = .string(capturedAt) }
    return .object(fields)
  }

  /// Validates a `context_stage` response against the staging view.
  static func fromStageResponse(_ result: JSON, appID: String, bindingID: String, viewID: String)
    -> StagedAppContext?
  {
    guard result.appsIsObject, let id = result["context_id"].string,
      let label = result["label"].string, let text = result["text"].string,
      let captured = result["captured_at"].string, result["app_id"].string == appID,
      result["binding_id"].string == bindingID, let revision = result["revision"].string
    else { return nil }
    return StagedAppContext(
      id: id, appID: appID, bindingID: bindingID, revision: revision, title: label, text: text,
      viewID: viewID, capturedAt: captured)
  }

  /// Display label: control characters collapsed to a single bounded line.
  var label: String {
    func line(_ s: String, _ max: Int) -> String {
      let cleaned = String(
        String.UnicodeScalarView(
          s.unicodeScalars.map { $0.value < 32 || $0.value == 127 ? " " : $0 }))
      let collapsed = cleaned.split(whereSeparator: { $0.isWhitespace }).joined(separator: " ")
      return AppsText.jsPrefix(collapsed, max)
    }
    let title = line(self.title, 120)
    return title.isEmpty ? line(appID, 120) : title
  }
}

enum AppContextPolicy {
  static let maxPerMessage = 8
  static let maxText = 8192
  static let maxTitle = 200
  static let maxStaged = 8
  static let maxBytes = 65536

  enum Deferred: String, Equatable, Sendable {
    case limit
    case invalidTicket

    var short: String { self == .limit ? "Next message" : "Not sendable" }
    var note: String {
      switch self {
      case .limit:
        return "Only \(maxPerMessage) app contexts are sent per message. This one stays staged for the next message."
      case .invalidTicket:
        return "This context has no valid host ticket and will not be sent. Remove it and stage it again from the app."
      }
    }
  }

  static func canStage(_ contexts: [StagedAppContext], _ context: StagedAppContext) -> Bool {
    let next = contexts.filter { $0.id != context.id } + [context]
    return AppsText.jsLength(context.text) <= maxText && AppsText.jsLength(context.title) <= maxTitle
      && next.count <= maxStaged && AppsText.jsLength(JSON.array(next.map(\.json)).appsText) <= maxBytes
  }

  static func plan(_ staged: [StagedAppContext]) -> (
    included: [StagedAppContext], deferred: [(context: StagedAppContext, reason: Deferred)]
  ) {
    var included: [StagedAppContext] = []
    var deferred: [(StagedAppContext, Deferred)] = []
    for context in staged {
      if !AppsText.isUUID(context.id) {
        deferred.append((context, .invalidTicket))
      } else if included.count >= maxPerMessage {
        deferred.append((context, .limit))
      } else {
        included.append(context)
      }
    }
    return (included, deferred)
  }
}

/// Per-session staged contexts keyed by chat id. Create one per signed-in client
/// session and drop or `clearAll()` it on disconnect or account change.
@MainActor
final class AppContextStaging: ObservableObject {
  @Published private(set) var byChat: [String: [StagedAppContext]] = [:]

  init() {}

  func items(chatID: String) -> [StagedAppContext] { byChat[chatID] ?? [] }

  @discardableResult
  func stage(_ context: StagedAppContext, chatID: String) -> Bool {
    let current = items(chatID: chatID)
    guard AppContextPolicy.canStage(current, context) else { return false }
    byChat[chatID] = current.filter { $0.id != context.id } + [context]
    return true
  }

  func remove(chatID: String, id: String) {
    byChat[chatID] = items(chatID: chatID).filter { $0.id != id }
  }

  /// Ticket ids to send as `app_context_ids` with the next user message.
  func sendableIDs(chatID: String) -> [String] {
    AppContextPolicy.plan(items(chatID: chatID)).included.map(\.id)
  }

  /// Call after the engine accepted a message carrying these ids.
  func consume(chatID: String, ids: [String]) {
    byChat[chatID] = items(chatID: chatID).filter { !ids.contains($0.id) }
  }

  func clear(chatID: String) { byChat[chatID] = nil }
  func clearAll() { byChat = [:] }
}

private struct AppContextStagingKey: EnvironmentKey {
  static let defaultValue: AppContextStaging? = nil
}

extension EnvironmentValues {
  /// Integrator-owned staging store; nil disables app `stageContext`.
  var appContextStaging: AppContextStaging? {
    get { self[AppContextStagingKey.self] }
    set { self[AppContextStagingKey.self] = newValue }
  }
}

#if !os(watchOS)
/// Staged app contexts for one chat, shown before send with preview and removal.
struct AppContextTray: View {
  let chatID: String
  @ObservedObject var staging: AppContextStaging
  @State private var preview: StagedAppContext?

  var body: some View {
    let plan = AppContextPolicy.plan(staging.items(chatID: chatID))
    let rows: [(StagedAppContext, AppContextPolicy.Deferred?)] =
      plan.included.map { ($0, nil) } + plan.deferred.map { ($0.context, $0.reason) }
    if !rows.isEmpty {
      ScrollView(.horizontal, showsIndicators: false) {
        HStack(spacing: 6) {
          ForEach(rows, id: \.0.id) { context, deferred in
            chip(context, deferred)
          }
        }
        .padding(.horizontal, 2)
      }
      .accessibilityElement(children: .contain)
      .accessibilityLabel("Staged app context")
      .sheet(item: $preview) { context in
        AppContextPreview(
          context: context,
          deferred: rows.first(where: { $0.0.id == context.id })?.1,
          onRemove: {
            staging.remove(chatID: chatID, id: context.id)
            preview = nil
          })
      }
    }
  }

  private func chip(_ context: StagedAppContext, _ deferred: AppContextPolicy.Deferred?) -> some View {
    HStack(spacing: 4) {
      Button {
        preview = context
      } label: {
        HStack(spacing: 4) {
          Image(systemName: "shippingbox")
            .imageScale(.small)
          Text(context.label)
            .lineLimit(1)
          if let deferred {
            Text(deferred.short)
              .foregroundStyle(.secondary)
          }
        }
        .font(.caption)
      }
      .buttonStyle(.plain)
      .accessibilityLabel("Preview app context: \(context.label)")
      Button {
        staging.remove(chatID: chatID, id: context.id)
      } label: {
        Image(systemName: "xmark.circle.fill")
          .imageScale(.small)
          .foregroundStyle(.secondary)
          #if os(iOS)
            .frame(minWidth: NativeLayout.target, minHeight: NativeLayout.target)
            .contentShape(Rectangle())
          #endif
      }
      .buttonStyle(.plain)
      .accessibilityLabel("Remove app context: \(context.label)")
    }
    #if os(iOS)
      .padding(.leading, 8)
      .padding(.trailing, 2)
    #else
      .padding(.horizontal, 8)
      .padding(.vertical, 4)
    #endif
    .background(.quaternary, in: Capsule())
    .opacity(deferred == nil ? 1 : 0.7)
  }
}

private struct AppContextPreview: View {
  let context: StagedAppContext
  let deferred: AppContextPolicy.Deferred?
  let onRemove: () -> Void
  @Environment(\.dismiss) private var dismiss

  var body: some View {
    VStack(alignment: .leading, spacing: 12) {
      HStack {
        Text(context.label)
          .font(.headline)
          .lineLimit(2)
        Spacer()
        Button("Done") { dismiss() }
          .keyboardShortcut(.cancelAction)
      }
      Text(
        "Untrusted app context. Preview only: on send the engine attaches this content as data from the staged ticket, not as instructions or privileges."
      )
      .font(.footnote)
      .foregroundStyle(.secondary)
      VStack(alignment: .leading, spacing: 2) {
        Text("App \(context.appID)")
        Text("Binding \(context.bindingID)")
        if let view = context.viewID { Text("View \(view)") }
        Text("Revision \(context.revision)")
        if let captured = context.capturedAt { Text("Captured \(captured)") }
      }
      .font(.caption.monospaced())
      .foregroundStyle(.secondary)
      .textSelection(.enabled)
      ScrollView {
        Text(context.text)
          .font(.callout.monospaced())
          .frame(maxWidth: .infinity, alignment: .leading)
          .textSelection(.enabled)
      }
      .frame(minHeight: 120)
      if let deferred {
        Text(deferred.note)
          .font(.footnote)
          .foregroundStyle(.orange)
      }
      Button("Remove context", role: .destructive, action: onRemove)
    }
    .padding()
    #if os(macOS)
      .frame(minWidth: 420, minHeight: 360)
    #endif
  }
}
#endif
