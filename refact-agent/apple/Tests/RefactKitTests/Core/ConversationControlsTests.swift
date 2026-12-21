#if !os(watchOS)
  import Foundation
  import Testing

  @testable import RefactKit

  @Suite struct ConversationControlsTests {
    @Test func findsLoadedTextByRowIDIgnoringCaseAndDiacritics() {
      let messages = [
        TXF.user("u1", "Please fix the café login bug"),
        TXF.assistant("a1", "I found the culprit in Auth.swift"),
      ]
      let rows = TranscriptProjector.project(messages)
      let anchors = ToolTranscript.anchorIDs(messages)

      let hits = ConversationFind.matches("auth.SWIFT", in: rows)
      #expect(hits.count == 1)
      #expect(hits.first?.label == "Assistant")
      #expect(hits.first?.snippet.contains("Auth.swift") == true)
      #expect(hits.first.map { anchors.contains($0.rowID) } == true)

      let accent = ConversationFind.matches("CAFE", in: rows)
      #expect(accent.map(\.label) == ["You"])
      #expect(accent.first.map { anchors.contains($0.rowID) } == true)

      #expect(ConversationFind.matches("not in this chat", in: rows).isEmpty)
    }

    @Test func blankQueryListsRequestsAndLastRequest() {
      let messages = [
        TXF.user("u1", "first ask"), TXF.assistant("a1", "done"), TXF.user("u2", "second ask"),
      ]
      let rows = TranscriptProjector.project(messages)
      let requests = ConversationFind.matches("   ", in: rows)
      #expect(requests.count == 2)
      #expect(requests.allSatisfy { $0.label == "Request" })
      #expect(requests.first?.snippet.hasPrefix("first ask") == true)
      #expect(requests.last?.snippet.hasPrefix("second ask") == true)
      #expect(ConversationFind.lastRequest(in: rows) == requests.last?.rowID)
      #expect(ConversationFind.lastRequest(in: []) == nil)
    }

    @Test func searchesToolCallArgumentsInsideGroupedRows() throws {
      let calls = TXCalls()
      let call = calls.call("search_pattern", ["pattern": .string("needleTermXYZ")])
      let messages = TXF.turn([TXF.assistant("a1", "", [call])], TXF.results([call]))
      let rows = TranscriptProjector.project(messages)

      let hit = try #require(ConversationFind.matches("needletermxyz", in: rows).first)
      #expect(hit.label.hasPrefix("Tool"))
      let row = try #require(rows.first { $0.id == hit.rowID })
      #expect(ConversationFind.members(row).contains { $0.index == hit.index })
      #expect(ToolTranscript.anchorIDs(messages).contains(hit.rowID))
    }

    @Test func resultsAreUniqueAndLimited() {
      let messages = (0..<10).map { TXF.user("u\($0)", "repeat token \($0)") }
      let rows = TranscriptProjector.project(messages)
      let all = ConversationFind.matches("token", in: rows)
      #expect(Set(all.map(\.id)).count == all.count)
      #expect(all.count == 10)
      #expect(ConversationFind.matches("token", in: rows, limit: 3).count == 3)
    }

    @Test func snippetTrimsAroundMatch() throws {
      let text =
        String(repeating: "a ", count: 100) + "TARGET\n\nnext" + String(repeating: " b", count: 100)
      let range = try #require(text.range(of: "TARGET"))
      let snippet = ConversationFind.snippet(text, around: range, radius: 10)
      #expect(snippet.hasPrefix("…"))
      #expect(snippet.hasSuffix("…"))
      #expect(snippet.contains("TARGET next"))
      #expect(snippet.count < 50)
      let short = "short"
      #expect(ConversationFind.snippet(short, around: short.startIndex..<short.startIndex) == short)
    }

    @Test func contentTextReadsStringsAndTextParts() {
      #expect(ConversationFind.contentText(.string("hi")) == "hi")
      let parts: JSON = .array([
        .object(["type": .string("text"), "text": .string("one")]),
        .object(["type": .string("image_url")]),
        .object(["m_type": .string("text"), "m_content": .string("two")]),
      ])
      #expect(ConversationFind.contentText(parts) == "one\ntwo")
      #expect(ConversationFind.contentText(.null) == nil)
      #expect(ConversationFind.words("contextFiles") == "Context files")
    }

    @Test func activityFollowsWebPrecedence() {
      func state(_ value: String) -> JSON { .object(["state": .string(value)]) }
      let working = ConversationStatus.activity(runtime: state("generating"))
      #expect(working.key == "working")
      #expect(working.inProgress)
      #expect(working.short == "Working")

      let tools = ConversationStatus.activity(runtime: state("executing_tools"))
      #expect(tools.label == "Running tools")
      #expect(tools.short == "Working")

      var approval = state("generating")
      approval["python_approvals"] = .array([.object(["request_id": .string("r1")])])
      #expect(ConversationStatus.activity(runtime: approval).key == "needs_approval")

      var paused = state("paused")
      paused["pause_reasons"] = .array([.object(["type": .string("confirmation")])])
      #expect(ConversationStatus.activity(runtime: paused).key == "needs_approval")
      #expect(ConversationStatus.activity(runtime: state("paused")).key == "paused")

      #expect(
        ConversationStatus.activity(runtime: state("idle"), pendingQuestions: 1).key
          == "waiting_user")
      #expect(ConversationStatus.activity(runtime: state("waiting_user_input")).key == "waiting_user")
      #expect(ConversationStatus.activity(runtime: state("interrupted")).short == "Interrupted")
      #expect(ConversationStatus.activity(runtime: state("completed")).tone == .success)
      #expect(ConversationStatus.activity(runtime: state("error")).tone == .danger)
      #expect(ConversationStatus.activity(runtime: state("something_new")).key == "idle")
      #expect(ConversationStatus.activity(runtime: .null).key == "idle")
    }

    @Test func activeAgentsDropTerminalAndSortByRecentActivity() {
      let runtime: JSON = .object([
        "background_agents": .array([
          .object([
            "agent_id": .string("b"), "title": .string("Older"), "status": .string("running"),
            "last_activity": .string("2024-01-01T00:00:00Z"), "progress": .string("reading"),
          ]),
          .object([
            "agent_id": .string("c"), "title": .string("Done"), "status": .string("completed"),
            "last_activity": .string("2024-02-01T00:00:00Z"),
          ]),
          .object(["agent_id": .string("a"), "status": .string("queued")]),
          .object([
            "agent_id": .string("d"), "title": .string("Newer"), "status": .string("running"),
            "current_tool": .string("shell"),
            "last_activity": .string("2024-01-02T00:00:00.250Z"),
          ]),
          .object(["agent_id": .string("e"), "status": .string("failed")]),
          .object(["title": .string("No id"), "status": .string("running")]),
        ])
      ])
      let agents = ConversationStatus.activeAgents(runtime)
      #expect(agents.map(\.id) == ["d", "b", "a"])
      #expect(agents.map(\.detail) == ["shell", "reading", "queued"])
      #expect(agents.map(\.title) == ["Newer", "Older", "a"])
      #expect(ConversationStatus.activeAgents(.null).isEmpty)
    }

    @Test func threadIdentityShowsOnlyTheServerAndSelectedProject() throws {
      let url = try #require(URL(string: "https://user:pass@example.org:8443/p/proj_1-2/?key=secret#private"))
      let api = APIClient(baseURL: url, token: "bearer", account: .object(["projectId": .string("other")]))
      let fields = ConversationThreadInfo.connection(api)
      #expect(fields.map(\.label) == ["Server", "Project"])
      #expect(fields.map(\.value) == ["https://example.org:8443", "proj_1-2"])
    }

    @Test func directConnectionUsesOnlySafeProjectIDs() throws {
      let url = try #require(URL(string: "http://[::1]:8080/"))
      func facts(_ project: String) -> [String] {
        let api = APIClient(baseURL: url, account: .object(["projectId": .string(project)]))
        return ConversationThreadInfo.connection(api).map(\.value)
      }
      #expect(facts("demo") == ["http://[::1]:8080", "demo"])
      #expect(facts("").last == "Direct connection")
      #expect(facts("name\u{202E}spoof").last == "Unavailable")
      let path = try #require(URL(string: "https://example.org/files/private"))
      #expect(ConversationThreadInfo.connection(APIClient(baseURL: path)).last?.value == "Unavailable")
    }

    @Test func threadInfoListsPresentScalarsOnly() {
      let thread: JSON = .object([
        "title": .string(" Fix bug "), "model": .string("model-x"), "mode": .string("legacy-hidden"),
        "boost_reasoning": .bool(true), "context_tokens_cap": .number(8000),
        "messages": .array([]),
      ])
      let fields = ConversationThreadInfo.fields(thread: thread, chatID: "chat-1")
      typealias Field = ConversationThreadInfo.Field
      #expect(
        fields == [
          Field(label: "Title", value: "Fix bug"), Field(label: "Model", value: "model-x"),
          Field(label: "Reasoning boost", value: "On"), Field(label: "Context cap", value: "8000"),
          Field(label: "Chat ID", value: "chat-1"),
        ])
    }
  }
#endif
