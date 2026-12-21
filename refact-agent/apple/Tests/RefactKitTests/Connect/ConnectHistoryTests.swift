import Foundation
import Testing

@testable import RefactKit

@Suite("Connect saved servers")
struct ConnectHistoryTests {
  private func withHistory(_ body: (ConnectHistory, UserDefaults) throws -> Void) rethrows {
    let suite = "refact.connect.tests.\(UUID().uuidString)"
    let defaults = UserDefaults(suiteName: suite)!
    defer { defaults.removePersistentDomain(forName: suite) }
    try body(ConnectHistory(defaults: defaults), defaults)
  }

  private func url(_ text: String) throws -> URL { try APIClient.validatedURL(text) }

  @Test func rememberDedupesNewestFirst() throws {
    try withHistory { history, _ in
      let a = try url("https://a.example/")
      let b = try url("https://b.example/p/x/")
      history.remember(a)
      history.remember(b, name: "x")
      let list = history.remember(a)
      #expect(list.map(\.url) == [a, b])
      #expect(history.load() == list)
      #expect(list[1].title == "x")
      #expect(list[1].subtitle == "Project · b.example")
      #expect(list[0].title == "a.example")
      #expect(list[0].subtitle == "Server")
    }
  }

  @Test func listIsCapped() throws {
    try withHistory { history, _ in
      for i in 0..<12 { history.remember(try url("https://s\(i).example/")) }
      let list = history.load()
      #expect(list.count == ConnectHistory.limit)
      #expect(list.first?.url == (try url("https://s11.example/")))
    }
  }

  @Test func forgetRemovesOnlyThatEntry() throws {
    try withHistory { history, defaults in
      let a = try url("https://a.example/")
      let b = try url("https://b.example/")
      history.remember(a)
      history.remember(b)
      #expect(history.forget(b).map(\.url) == [a])
      history.forget(a)
      #expect(defaults.data(forKey: ConnectHistory.key) == nil)
    }
  }

  @Test func unvalidatedURLsAreNeverStored() {
    withHistory { history, defaults in
      for text in [
        "https://a.example/p/x/?daemon_token=secret", "https://a.example/p/x/#/chat/c1",
        "http://a.example/?token=x", "https://user@a.example/",
      ] {
        history.remember(URL(string: text)!)
      }
      #expect(history.load().isEmpty)
      #expect(defaults.data(forKey: ConnectHistory.key) == nil)
    }
  }

  @Test func httpRecentsAreDistinctAndStillRequireConfirmation() throws {
    try withHistory { history, _ in
      let a = try url("http://lan.example/")
      let b = try url("https://lan.example/")
      history.remember(b)
      history.remember(a)
      let saved = history.load()
      #expect(saved.map(\.url) == [a, b])
      let first = try #require(saved.first)
      #expect(first.subtitle.contains("HTTP"))
      #expect(ConnectAddress.requiresHTTPConfirmation(first.url))
    }
  }

  @Test func tamperedEntriesAreDroppedOnLoad() {
    withHistory { history, defaults in
      let raw = """
        [{"url":"https://ok.example/"},{"url":"https://bad.example/?daemon_token=x"},
         {"url":"https://bad.example/p/a/#/chat/c"},{"url":"http://lan.example/#/chat/c"},
         {"url":"https://ok.example/"},{"url":"https://ok2.example/p/a/","name":" a\\u0007b "}]
        """
      defaults.set(Data(raw.utf8), forKey: ConnectHistory.key)
      let list = history.load()
      #expect(list.map(\.url.absoluteString) == ["https://ok.example/", "https://ok2.example/p/a/"])
      #expect(list[1].name == "ab")
    }
  }

  @Test func storedBytesHoldOnlyURLAndName() throws {
    try withHistory { history, defaults in
      let request = try ConnectAddress.parse("https://h.example/p/a/?chat=c41#/chat/c41")
      #expect(request.chatID == "c41")
      history.remember(request.baseURL, name: "alpha")
      let stored = String(decoding: defaults.data(forKey: ConnectHistory.key) ?? Data(), as: UTF8.self)
      #expect(!stored.contains("c41"))
      #expect(!stored.contains("chat"))
      #expect(stored.contains("alpha"))
    }
  }

  @Test func namesAreTrimmedAndCapped() throws {
    try withHistory { history, _ in
      let list = history.remember(try url("https://a.example/"), name: String(repeating: "n", count: 200))
      #expect(list[0].name?.count == 80)
      #expect(history.remember(try url("https://a.example/"), name: "   ")[0].name == nil)
    }
  }
}
