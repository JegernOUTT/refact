#if os(macOS)
  import Foundation
  import Testing
  @testable import RefactKit

  @Suite @MainActor struct LoopbackTests {
    private func until(_ condition: () -> Bool) async throws {
      let deadline = ContinuousClock.now.advanced(by: .seconds(12))
      while !condition() && ContinuousClock.now < deadline {
        try await Task.sleep(for: .milliseconds(20))
      }
      try #require(condition())
    }

    @Test(arguments: ["engine", "daemon", "basic", "project", "dual"])
    func authenticatedServer(_ kind: String) async throws {
      let server = Process()
      let output = Pipe()
      let script = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        .deletingLastPathComponent().deletingLastPathComponent().appendingPathComponent("Support/fixture.py")
      server.executableURL = URL(fileURLWithPath: "/usr/bin/env")
      server.arguments = ["python3", "-Bu", script.path, "--login", kind == "project" ? "daemon" : kind]
      server.standardOutput = output
      try server.run()
      defer {
        if server.isRunning { server.terminate() }
        server.waitUntilExit()
      }
      let data = output.fileHandleForReading.availableData
      let line = try #require(String(data: data, encoding: .utf8)?.split(separator: "\n").first)
      let root = try #require(line.split(separator: " ").last)
      let url = try APIClient.validatedURL(String(root) + (kind == "project" ? "p/fixture/" : ""))
      try #require(url.host == "127.0.0.1" && url.port != nil)
      let name = UUID().uuidString
      let defaults = try #require(UserDefaults(suiteName: name))
      defer { defaults.removePersistentDomain(forName: name) }
      let history = ConnectHistory(defaults: defaults)
      let connection = Connection(history: history)
      defer { connection.disconnect() }
      connection.connect(url: url, token: nil, chat: "deep-link")
      try await until { !connection.connecting }
      let pending = try #require(connection.pending, "\(connection.notice ?? "No prompt")")
      #expect(connection.workspace == nil && connection.daemon == nil && history.load().isEmpty)
      #expect(connection.ownerLogin == (kind == "basic"))
      if kind == "dual" {
        #expect(connection.offersAccount && !connection.ownerLogin)
        connection.switchLogin()
        #expect(connection.ownerLogin)
      }
      let owner = kind == "basic" || kind == "dual"
      let username = owner ? "refact" : "fixture-user"
      connection.verify(pending, credentials: (username, "no"))
      try await until { !connection.connecting }
      #expect(connection.pending != nil && connection.notice != nil && connection.workspace == nil)
      connection.verify(pending, credentials: (username, owner ? "synthetic" : "synthetic+&="))
      try await until { !connection.connecting }
      if kind == "daemon" {
        let dashboard = try #require(connection.daemon, "\(connection.notice ?? "Not a dashboard")")
        #expect(dashboard.session === pending.session && dashboard.isMember)
        #expect(connection.workspace == nil)
        connection.choose(try dashboard.project("fixture"), name: "Test")
        try await until { !connection.connecting }
      }
      let model = try #require(connection.workspace, "\(connection.notice ?? "No workspace")")
      #expect(model.selected == "deep-link" && connection.pending == nil && connection.daemon == nil)
      #expect(model.api.isMember == !owner)
      #expect(model.api.projectID == (["daemon", "project"].contains(kind) ? "fixture" : ""))
      #expect(model.api.session === pending.session)
      let historyTask = Task { await model.watchHistory() }
      defer { historyTask.cancel() }
      try await until { model.hasSnapshot || model.historyError != nil }
      #expect(model.hasSnapshot && model.historyError == nil && !model.history.entries.isEmpty)
      #expect(history.load().first?.url == model.api.baseURL)
      connection.disconnect()
      connection.connect(url: url, token: nil, chat: nil)
      try await until { !connection.connecting }
      #expect(connection.pending != nil && connection.workspace == nil && connection.daemon == nil)
    }

    @Test func sharedStreamPaginatesBrowsesAndReconciles() async throws {
      let server = Process()
      let output = Pipe()
      let script = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        .deletingLastPathComponent().deletingLastPathComponent().appendingPathComponent(
          "Support/fixture.py")
      server.executableURL = URL(fileURLWithPath: "/usr/bin/env")
      server.arguments = ["python3", "-u", script.path, "--port", "0", "--delay", "0.15"]
      server.standardOutput = output
      try server.run()
      defer {
        if server.isRunning { server.terminate() }
        server.waitUntilExit()
      }
      let data = output.fileHandleForReading.availableData
      let line = try #require(String(data: data, encoding: .utf8)?.split(separator: "\n").first)
      let root = try #require(line.split(separator: " ").last)
      let url = try APIClient.validatedURL(String(root) + "p/fixture/")
      try #require(url.host == "127.0.0.1" && url.port != nil && url.path == "/p/fixture")
      let api = try await APIClient(baseURL: url).verified()
      defer { api.session.invalidateAndCancel() }
      let bus = EventBus(api: api)
      defer { bus.stop() }
      let id = "5eed0000-0000-4000-8000-000000000001"
      let workspace = WorkspaceModel(api: api, bus: bus, initial: id)
      let history = Task { await workspace.watchHistory() }
      let store = ChatStore(api: api, bus: bus, chatID: id)
      let chat = Task { await store.run() }
      defer {
        chat.cancel()
        history.cancel()
      }
      try await until { workspace.hasSnapshot && store.ready }
      try #require(
        store.thread["id"].string == id && store.thread["model"].string == "fixture/echo")
      #expect(workspace.history.entries.count == 3)
      workspace.more()
      workspace.more()
      try await until { workspace.history.entries.count == 5 && workspace.history.next == nil }
      let files = workspace.files
      files.start()
      defer { files.stop() }
      try await until {
        files.children["/fixture"]?.contains(where: { $0.name == "README.md" }) == true
      }
      #expect(files.children["/fixture/Sources"] == nil)
      files.expand("/fixture/Sources")
      try await until { files.children["/fixture/Sources"]?.isEmpty == false }
      let document = try await files.service.read("/fixture/README.md")
      #expect(document.content.hasPrefix("# Fixture"))
      files.stop()
      let count = store.messages.count
      try await store.send("Check the fixture")
      try await until { store.messages.last?["_streaming"].bool == true }
      try await until {
        !store.busy && store.messages.count == count + 2
          && store.messages.last?["_streaming"].bool != true
      }
      #expect(store.messages.last?["content"].string?.contains("Fixture reply") == true)
      try await store.send("Abort the synthetic turn")
      try await until { store.busy }
      try await store.stop()
      try await until { !store.busy }
      #expect(store.error == nil)
      let created = try await workspace.create()
      #expect(workspace.selected == created)
      try await until { workspace.history.entries.contains(where: { $0.id == created }) }
    }
  }
#endif
