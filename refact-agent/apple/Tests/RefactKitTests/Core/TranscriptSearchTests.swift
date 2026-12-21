#if !os(watchOS)
  import Testing

  @testable import RefactKit

  @Suite struct TranscriptSearchTests {
    @Test func allLoadedMatchesAreReachableInDisplayOrder() async throws {
      let messages = (1...243).map { TXF.user("u\($0)", "Café \($0)") }
      let projector = TranscriptProjector()
      let input = TranscriptSearch.Input(projector: projector, messages: messages)
      let search = TranscriptSearch(query: "CAFE")
      let hits = try #require(await search.matches(in: input))
      let anchors = await ToolTranscript.anchorIDs(messages)
      #expect(hits.map(\.rowID) == anchors)
      #expect(hits.count == 243)
      #expect(ConversationFind.matches("CAFE", in: Array(input.snapshot)) == hits)
      var state = ConversationFind.State()
      state.query = "CAFE"
      #expect(state.receive(hits, for: "CAFE") == nil)
      #expect(state.status == "Showing 60 of 243 matches in loaded messages")
      for _ in 0..<4 { state.showMore() }
      #expect(state.results?.prefix(state.limit).last?.rowID == "u243")
      #expect(state.status == "243 matches in loaded messages")
      state.invalidateHistory()
      #expect(state.submit() == nil)
      #expect(state.receive(Array(hits.dropFirst()), for: "CAFE") == "u2")
      state.query = "no hits"
      #expect(state.limit == 60)
      #expect(state.results == nil)
      #expect(state.receive([], for: "no hits") == nil)
      #expect(state.status == "No matches in loaded messages")
    }

    @Test func blankShowsOnlyRequestsAndReturnWaitsForCurrentSingleCharacterSearch() async throws {
      let input = TranscriptSearch.Input(
        projector: TranscriptProjector(), messages: [TXF.user("u", "ask"), TXF.assistant("a", "β")])
      let requests = try #require(await TranscriptSearch(query: " \n ").matches(in: input))
      let hits = try #require(await TranscriptSearch(query: "β").matches(in: input))
      #expect(requests.map(\.rowID) == ["u"])
      #expect(hits.map(\.rowID) == ["a"])
      var state = ConversationFind.State()
      #expect(state.submit() == nil)
      state.query = " β "
      #expect(state.submit() == nil)
      #expect(state.receive(requests, for: "") == nil)
      #expect(state.results == nil)
      #expect(state.receive(hits, for: "β") == "a")
      #expect(state.receive(hits, for: "β") == nil)
      #expect(state.submit() == "a")
      state.query = "new"
      #expect(state.submit() == nil)
      state.query = " \n "
      #expect(state.receive(requests, for: "") == nil)
      #expect(state.status == "1 request in loaded messages")
    }

    @Test func streamRescansOnlyTailAndRebuildsAfterEarlierPageOrReplacement() async throws {
      let projector = TranscriptProjector()
      let search = TranscriptSearch(query: "token")
      var messages = (0..<240).map { TXF.user("u\($0)", "token \($0)") }
      messages += TXF.streaming([TXF.assistant("draft", "waiting")])
      for content in ["waiting", "TOKEN 1", "TOKEN 2", "removed", "token 3"] {
        messages[240]["content"] = TXF.s(content)
        let input = TranscriptSearch.Input(projector: projector, messages: messages)
        let hits = try #require(await search.matches(in: input))
        #expect(hits.count == (content.lowercased().contains("token") ? 241 : 240))
        if hits.count == 241 {
          #expect(hits.last?.rowID == "draft")
          #expect(hits.last?.snippet == content)
        }
      }
      #expect(await search.historyScans == 1)
      messages[0]["content"] = TXF.s("edited")
      let changed = TranscriptSearch.Input(projector: projector, messages: messages)
      #expect(await search.matches(in: changed)?.first?.rowID == "u1")
      messages.insert(TXF.user("earlier", "token"), at: 0)
      let page = TranscriptSearch.Input(projector: projector, messages: messages)
      let hits = try #require(await search.matches(in: page))
      #expect(hits.first?.rowID == "earlier")
      #expect(hits.last?.index == 241)
      #expect(await search.historyScans == 3)
    }

    @Test func groupedToolsUseTheVisibleRowAndRefreshSameIDResultsAcrossChats() async throws {
      let f = TXCalls()
      let calls = [f.call("cat"), f.call("tree")]
      var outputs = TXF.results(calls)
      outputs[0]["content"] = TXF.s("needle in loaded output")
      let messages = TXF.turn(
        [TXF.assistant("a", "Checking", calls)], outputs, [TXF.assistant("reply", "Done")])
      let first = TranscriptProjector()
      let second = TranscriptProjector()
      let search = TranscriptSearch(query: "needle")
      let input = TranscriptSearch.Input(projector: first, messages: messages)
      let run = try #require(TXF.runs(Array(input.snapshot)).first)
      let hits = try #require(await search.matches(in: input))
      #expect(hits.map(\.rowID) == [run.id])
      #expect(hits.map(\.index) == [1])
      var other = messages
      other[2]["content"] = TXF.s("different chat")
      let switched = TranscriptSearch.Input(projector: second, messages: other)
      #expect(await search.matches(in: switched) == [])
    }

    @Test func cancelledQueryCannotInstallPartialHistory() async {
      let input = TranscriptSearch.Input(
        projector: TranscriptProjector(), messages: TXF.turn([TXF.assistant("reply", "Done")]))
      let search = TranscriptSearch(query: "go")
      let task = Task {
        withUnsafeCurrentTask { $0?.cancel() }
        return await search.matches(in: input)
      }
      #expect(await task.value == nil)
      #expect(await search.historyScans == 0)
      #expect(await search.matches(in: input)?.first?.rowID == "u1")
    }
  }
#endif
