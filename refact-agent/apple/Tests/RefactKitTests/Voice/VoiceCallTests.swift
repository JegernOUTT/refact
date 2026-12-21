#if os(iOS) || os(macOS)
  import Foundation
  import SwiftUI
  import Testing
  @testable import RefactKit

  struct VoiceCallTests {
    private let owner = chatJSON(#"{"mode":"off","caller":{"kind":"owner"},"workspaceSyncAllowed":true}"#)
    private let revision = "123456781234423482341234567890ab.0000000000000001"
    private let session = "12345678-1234-4234-8234-1234567890ab"
    private let taskID = "12345678-1234-4234-8234-1234567890ac"
    private let sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"
    private var answer: JSON {
      .object(["type": .string("answer"), "session": .string(session), "sdp": .string(sdp)])
    }

    private func state(thread: String = "", paused: Bool = false) -> ChatState {
      var payload = ChatFixture.snapshot(seq: 1).payload
      payload["thread"] = chatJSON(ChatFixture.thread(thread))
      payload["settings_revision"] = .string(revision)
      payload["runtime"]["paused"] = .bool(paused)
      var state = ChatState(chatID: ChatFixture.chatID)
      _ = state.receive(ChatFrame(type: "snapshot", payload: payload))
      return state
    }

    private func feed(_ event: JSON, to stream: inout VoiceStream) throws -> VoiceStream.Event? {
      for byte in try JSONEncoder().encode(event) { _ = try stream.read(byte) }
      _ = try stream.read(13)
      return try stream.read(10)
    }

    @Test func scopedOfferUsesProjectAuthenticationAndOnlyAudio() throws {
      let api = APIClient(baseURL: try APIClient.validatedURL("https://example.invalid/p/demo/"),
                          token: "synthetic", account: owner)
      let target = try VoiceTarget(state: state(), account: owner)
      let request = try target.subscribe(api: api, sdp: sdp)
      #expect(request.url?.path == "/p/demo/v1/voice/call/subscribe")
      #expect(request.httpMethod == "POST")
      #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer synthetic")
      #expect(request.value(forHTTPHeaderField: "Origin") == "https://example.invalid")
      #expect(request.value(forHTTPHeaderField: "Accept") == "application/x-ndjson")
      let data = try #require(request.httpBody)
      let body = try JSONDecoder().decode(JSON.self, from: data)
      #expect(body == .object([
        "chat_id": .string(ChatFixture.chatID), "settings_revision": .string(revision), "sdp": .string(sdp),
      ]))
      #expect(throws: VoiceFailure.media) { try target.subscribe(api: api, sdp: sdp + "m=video 0\r\n") }
      #expect(throws: VoiceFailure.media) { try target.subscribe(api: api, sdp: "v=0") }
      #expect(throws: VoiceFailure.media) { try target.subscribe(api: api, sdp: sdp + String(repeating: "x", count: 65536)) }
    }

    @Test func rejectsUnverifiedOwnerRemoteHTTPAndUntrustedChat() throws {
      let remote = try APIClient.validatedURL("https://example.invalid/")
      let http = try APIClient.validatedURL("http://example.invalid/")
      #expect(throws: VoiceFailure.secure) { try VoiceTarget.checkAccess(APIClient(baseURL: http, account: owner)) }
      var account = owner
      account["caller"]["kind"] = .string("account")
      #expect(throws: VoiceFailure.host) { try VoiceTarget.checkAccess(APIClient(baseURL: remote, account: account)) }
      var anonymous = owner
      anonymous["workspaceSyncAllowed"] = .bool(false)
      try VoiceTarget.checkAccess(APIClient(baseURL: remote, account: anonymous))
      anonymous["projectId"] = .string("project")
      #expect(throws: VoiceFailure.host) { try VoiceTarget.checkAccess(APIClient(baseURL: remote, account: anonymous)) }
      #expect(throws: VoiceFailure.attention) { try VoiceTarget(state: state(paused: true), account: owner) }
      #expect(throws: VoiceFailure.chat) { try VoiceTarget(state: state(thread: #", "parent_id":"other""#), account: owner) }
      #expect(throws: VoiceFailure.chat) { try VoiceTarget(state: state(thread: #", "created_by":"other""#), account: owner) }
      var stale = state()
      _ = stale.receive(ChatFrame(type: "refreshing", payload: .null))
      #expect(throws: VoiceFailure.chat) { try VoiceTarget(state: stale, account: owner) }
      #expect(throws: VoiceFailure.chat) { try VoiceTarget(state: ChatState(chatID: "new"), account: owner) }
    }

    @Test func streamRequiresAnswerAndSeparatesPartialCaptions() throws {
      var stream = VoiceStream()
      let user = chatJSON(#"{"type":"transcript","role":"user","text":"hi 🐝","done":false}"#)
      let assistant = chatJSON(#"{"type":"transcript","role":"assistant","text":"a","done":false}"#)
      let final = chatJSON(#"{"type":"transcript","role":"user","text":"final","done":true}"#)
      #expect(throws: VoiceFailure.invalid) { try feed(user, to: &stream) }
      #expect(try feed(chatJSON(#"{"type":"ping"}"#), to: &stream) == nil)
      #expect(try feed(answer, to: &stream) == .answer(sdp))
      #expect(try feed(user, to: &stream) == .transcript("user", "hi 🐝"))
      #expect(try feed(assistant, to: &stream) == .transcript("assistant", "a"))
      #expect(try feed(user, to: &stream) == .transcript("user", "hi 🐝hi 🐝"))
      #expect(try feed(final, to: &stream) == .transcript("user", "final"))
      #expect(try feed(user, to: &stream) == .transcript("user", "hi 🐝"))
      #expect(throws: VoiceFailure.invalid) { try feed(answer, to: &stream) }
      #expect(throws: VoiceFailure.ended) { try feed(chatJSON(#"{"type":"closed"}"#), to: &stream) }
    }

    @Test func tasksRequireReviewAndRepliesDoNotContainChatContent() throws {
      var stream = VoiceStream()
      let task: JSON = .object(["type": .string("task"), "id": .string(taskID), "text": .string("/test")])
      #expect(throws: VoiceFailure.invalid) { try feed(task, to: &stream) }
      _ = try feed(answer, to: &stream)
      let request = VoiceRequest(session: session, id: taskID, text: "/test")
      #expect(try feed(task, to: &stream) == .review(request))
      #expect(throws: VoiceFailure.invalid) { try feed(task, to: &stream) }
      #expect(request.reply(.keepPrivate) == .object([
        "session": .string(session), "id": .string(taskID), "text": .string("private"),
      ]))
      #expect(request.reply(.declined)["text"] == .string("declined"))
    }

    @Test func malformedOrUnboundedEventsFailWithoutExposingPayloads() throws {
      var stream = VoiceStream()
      _ = try stream.read(255)
      #expect(throws: VoiceFailure.invalid) { try stream.read(10) }
      #expect(throws: VoiceFailure.invalid) { try feed(.null, to: &stream) }
      for _ in 0..<1_048_576 { _ = try stream.read(65) }
      #expect(throws: VoiceFailure.invalid) { try stream.read(65) }
      let failure = HTTPFailure(status: 403, body: Data("secret".utf8))
      #expect(VoiceFailure.describe(failure) == VoiceFailure.host.message)
    }

    @MainActor @Test func stopWhilePermissionIsPendingIgnoresLateResult() async throws {
      let harness = EventBusHarness()
      let key = BusFixtures.chat(ChatFixture.chatID)
      let observer = BusCollector(harness.bus.events(key.topic, chatID: ChatFixture.chatID))
      defer { observer.cancel(); harness.bus.stop() }
      await harness.admit()
      harness.send(BusFixtures.record(key, "snapshot", "0", 1, ChatFixture.snapshot(seq: 0).payload))
      #expect(await busEventually(harness.scheduler) { observer.events.count == 1 })
      let api = APIClient(baseURL: try APIClient.validatedURL("https://example.invalid/"), account: owner)
      var prompt: CheckedContinuation<Bool, Never>?
      let call = VoiceCall(api: api, bus: harness.bus, chatID: ChatFixture.chatID) {
        await withCheckedContinuation { prompt = $0 }
      }
      defer { call.stop(); prompt?.resume(returning: false) }
      call.focus(.active)
      call.start()
      #expect(await busEventually(harness.scheduler) { harness.controls.count == 2 })
      #expect(call.phase == .checking)
      #expect(prompt == nil)
      var payload = ChatFixture.snapshot(seq: 1).payload
      payload["settings_revision"] = .string(revision)
      harness.send(BusFixtures.ack(2))
      harness.send(BusFixtures.record(key, "snapshot", "1", 2, payload))
      #expect(await busEventually(harness.scheduler) { prompt != nil })
      #expect(call.phase == .permission)
      call.focus(.background)
      let reason = call.error
      #expect(call.phase == .idle)
      prompt?.resume(returning: false)
      prompt = nil
      await harness.settle()
      #expect(call.error == reason)
      #expect(call.media == nil)
      #expect(!observer.finished)
    }

    @MainActor @Test func openingOrClosingSheetDoesNotAcquireAudio() throws {
      let api = APIClient(baseURL: try APIClient.validatedURL("https://example.invalid/"), account: owner)
      let call = VoiceCall(api: api, bus: EventBus(api: api), chatID: ChatFixture.chatID) { false }
      call.focus(.active)
      #expect(call.phase == .idle)
      #expect(call.media == nil)
      call.start()
      #expect(call.error == VoiceFailure.disconnected.message)
      call.stop()
      call.stop()
      #expect(call.phase == .idle)
      #expect(call.pending == nil)
      #expect(call.media == nil)
    }
  }
#endif
