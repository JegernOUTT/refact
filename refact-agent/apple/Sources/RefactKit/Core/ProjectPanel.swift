import SwiftUI

struct SavedChatLayout: Identifiable {
  let name: String
  let id: String
  let chats: [String]
  let surfaceCount: Int
  init?(_ record: JSON) {
    guard let id = record["id"].string, let name = record["name"].string, !name.isEmpty,
      case .array(let tabs) = record["layout"]["tabs"], tabs.count <= 4096
    else { return nil }
    self.id = id
    self.name = name
    var surfaces = [String]()
    let groups = record["layout"]["groups"]
    for key in tabs.compactMap(\.string) {
      let root = groups[key]["root"]
      if root == .null {
        surfaces.append(key)
        continue
      }
      var stack = [root]
      var visited = 0
      while let item = stack.popLast() {
        visited += 1
        guard visited < 8192, surfaces.count <= 4096 else { return nil }
        if item["kind"].string == "split" {
          stack.append(contentsOf: item["children"].array.reversed())
        } else if item["kind"].string == "leaf" {
          surfaces += item["tabIds"].array.compactMap(\.string)
        } else {
          return nil
        }
      }
    }
    guard surfaces.count <= 4096, Set(surfaces).count == surfaces.count else { return nil }
    surfaceCount = surfaces.count
    chats = surfaces.compactMap { key in
      guard key.hasPrefix("chat:"), key.wholeMatch(of: #/chat:[a-zA-Z0-9_-]{1,128}/#) != nil else {
        return nil
      }
      return String(key.dropFirst(5))
    }
  }
}

struct ProjectPanel: View {
  @ObservedObject var model: WorkspaceModel
  let section: Destination
  let open: (String) -> Void
  private struct Scope: Equatable {
    let section: Destination
    let chat: String?
    let attempt: Int
  }
  private var scope: Scope {
    Scope(section: section, chat: section == .git ? nil : model.selected, attempt: attempt)
  }
  @State private var loaded: Scope?
  @State private var value: JSON = .null
  @State private var problem: String?
  @State private var attempt = 0
  var body: some View {
    VStack(alignment: .leading, spacing: 0) {
      List {
        if loaded != scope { ProgressView() } else if let problem {
          Text(problem)
          Button("Retry") {
            model.bus.resume()
            attempt += 1
          }
        } else if value == .null {
          ProgressView()
        } else {
          switch section {
          case .agents: agents
          case .scripts: scripts
          case .git: git
          default: EmptyView()
          }
        }
      }
    }.task(id: scope) { [scope] in await load(scope) }
  }
  private func load(_ key: Scope) async {
    guard !Task.isCancelled, scope == key else { return }
    value = .null
    problem = nil
    loaded = key
    do {
      var topic: String
      var chatID: String?
      switch section {
      case .git: topic = "workspace.git"
      case .agents, .scripts:
        guard let id = key.chat else {
          problem = "Open a chat first."
          return
        }
        topic = section == .agents ? "agents.status" : "python.workspace"
        chatID = id
      default: return
      }
      for try await frame in model.bus.events(topic, chatID: chatID) {
        guard !Task.isCancelled, scope == key else { return }
        switch frame.type {
        case "reset": value = .null
        case "unavailable":
          value = .null
          problem = "This view is unavailable."
        case "snapshot", "delta":
          switch section {
          case .git: guard case .array = frame.payload["roots"] else { throw ClientIssue.payload }
          case .agents: guard case .array = frame.payload else { throw ClientIssue.payload }
          case .scripts:
            guard frame.payload["chat_id"].string == chatID, case .array = frame.payload["runs"]
            else { throw ClientIssue.payload }
          default: break
          }
          value = frame.payload
          problem = nil
        default: break
        }
      }
    } catch {
      if !Task.isCancelled, scope == key {
        value = .null
        problem = error.localizedDescription
      }
    }
  }
  @ViewBuilder var agents: some View {
    if value.array.isEmpty { Text("No agents for this chat") }
    ForEach(Array(value.array.enumerated()), id: \.offset) { _, agent in
      let id = agent["child_chat_id"].string ?? agent["childChatId"].string
      Button {
        if let id { open(id) }
      } label: {
        VStack(alignment: .leading, spacing: 4) {
          Text(agent["title"].string ?? "Agent").font(.headline)
          if let state = agent["status"].string {
            Text(state.replacingOccurrences(of: "_", with: " ").capitalized).foregroundStyle(
              .secondary)
          }
          if let progress = agent["progress"].string { Text(progress).lineLimit(3).font(.caption) }
        }
      }.disabled(id?.isEmpty != false)
    }
  }
  @ViewBuilder var scripts: some View {
    let runs = value["runs"].array
    if runs.isEmpty { Text("No script runs yet") }
    Section("Recent runs") {
      ForEach(Array(runs.prefix(50).enumerated()), id: \.offset) { _, r in
        VStack(alignment: .leading, spacing: 3) {
          Text(r["description"].string ?? r["code_preview"].string ?? "Script").lineLimit(2)
          Text(
            (r["status"].string ?? "Unknown").replacingOccurrences(of: "_", with: " ").capitalized
          ).font(.caption).foregroundStyle(.secondary)
        }
      }
    }
    Section("Artifacts") {
      ForEach(Array(value["artifacts"].array.enumerated()), id: \.offset) { _, a in
        if let path = a["rel_path"].string { Label(path, systemImage: "paperclip") }
      }
    }
  }
  @ViewBuilder var git: some View {
    let roots = value["roots"].array
    if roots.isEmpty { Text("No repositories") }
    ForEach(Array(roots.enumerated()), id: \.offset) { _, root in
      Section(root["root"].string ?? "Repository") {
        Label(root["branch"].string ?? "Detached HEAD", systemImage: "arrow.triangle.branch")
        ForEach(["staged", "unstaged", "untracked", "conflicted"], id: \.self) { key in
          let rows = root[key].array
          if !rows.isEmpty { Text(key.capitalized).font(.headline) }
          ForEach(Array(rows.enumerated()), id: \.offset) { _, item in
            if let name = item["relative_path"].string ?? item.string {
              LabeledContent(name, value: item["status"].string?.capitalized ?? "")
            }
          }
        }
      }
    }
  }
}
