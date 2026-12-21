import Foundation
import Testing

@testable import RefactKit

private let channel = "0123456789abcdef0123456789abcdef"

private func request(_ id: String, _ method: String, _ params: JSON? = nil, channel: String = channel, generation: Int = 1)
  -> JSON
{
  var fields: [String: JSON] = [
    "type": .string("refact-app"), "v": .number(1), "channel": .string(channel),
    "generation": .number(Double(generation)), "kind": .string("request"), "id": .string(id),
    "method": .string(method),
  ]
  if let params { fields["params"] = params }
  return .object(fields)
}

@MainActor
private final class Recorder {
  var posted: [JSON] = []
  var rejected: [String] = []
  lazy var bridge: AppBridgeHost = {
    let bridge = AppBridgeHost(channel: channel, generation: 1) { [unowned self] env in
      posted.append(env)
      return true
    }
    bridge.onRejected = { [unowned self] reason in rejected.append(reason) }
    return bridge
  }()

  func response(_ id: String) -> JSON? { posted.last { $0["id"].string == id } }
}

@MainActor
private func settle(_ condition: () -> Bool) async {
  for _ in 0..<200 where !condition() { await Task.yield() }
}

@Suite struct AppSDKProtocolTests {
  @Test func parseEnforcesChannelGenerationIdsAndMethods() {
    #expect(AppBridgeProtocol.parse(request("c1", "ready"), channel: channel, generation: 1) != nil)
    #expect(AppBridgeProtocol.parse(request("c1", "ready", channel: "other-channel"), channel: channel, generation: 1) == nil)
    #expect(AppBridgeProtocol.parse(request("c1", "ready", generation: 2), channel: channel, generation: 1) == nil)
    #expect(AppBridgeProtocol.parse(request("x1", "ready"), channel: channel, generation: 1) == nil)
    #expect(AppBridgeProtocol.parse(request("c1234567890123456", "ready"), channel: channel, generation: 1) == nil)
    #expect(AppBridgeProtocol.parse(request("c1", "bad method"), channel: channel, generation: 1) == nil)
    var wrongVersion = request("c1", "ready")
    wrongVersion["v"] = .number(2)
    #expect(AppBridgeProtocol.parse(wrongVersion, channel: channel, generation: 1) == nil)
    var failed = request("c1", "ready")
    failed["kind"] = .string("response")
    failed["ok"] = .bool(false)
    #expect(AppBridgeProtocol.parse(failed, channel: channel, generation: 1) == nil)
    failed["error"] = .object(["code": .string("x"), "message": .string("y")])
    #expect(AppBridgeProtocol.parse(failed, channel: channel, generation: 1)?.error?.code == "x")
  }

  @Test func sanitizeBoundsChildRequests() throws {
    func sanitized(_ method: String, _ params: JSON?) -> AppChildRequest? {
      AppBridgeProtocol.parse(request("c1", method, params), channel: channel, generation: 1)
        .flatMap(AppBridgeProtocol.sanitize)?.request
    }
    #expect(sanitized("ready", .object(["sdkVersion": .string(String(repeating: "9", count: 40))])) == .ready(sdkVersion: String(repeating: "9", count: 32)))
    #expect(sanitized("state.get", nil) == .stateGet)
    #expect(sanitized("state.set", .object([:])) == nil)
    #expect(sanitized("state.set", .object(["state": .null])) == .stateSet(state: .null))
    #expect(sanitized("event.emit", .object(["name": .string("bad name")])) == nil)
    #expect(sanitized("event.emit", .object(["name": .string("weather.update")])) == .eventEmit(name: "weather.update", payload: .null))
    #expect(sanitized("context.stage", .object(["text": .string("")])) == nil)
    #expect(sanitized("context.stage", .object(["text": .string(String(repeating: "x", count: 200_001))])) == nil)
    #expect(
      sanitized("context.stage", .object(["text": .string("t"), "label": .string(String(repeating: "l", count: 300))]))
        == .contextStage(text: "t", label: String(repeating: "l", count: 200)))
    #expect(sanitized("action.request", .object(["name": .string("refresh"), "payload": .number(1)])) == .actionRequest(name: "refresh", payload: .number(1)))
    #expect(sanitized("shell.exec", .object([:])) == nil)
    // Host-namespace ids are never accepted as child requests.
    let hostID = AppBridgeProtocol.parse(request("h1", "ready"), channel: channel, generation: 1)
    #expect(hostID.flatMap(AppBridgeProtocol.sanitize) == nil)
  }

  @Test func channelsAreRandomHex() {
    let a = AppBridgeProtocol.newChannel()
    #expect(a.count == 32)
    #expect(a != AppBridgeProtocol.newChannel())
    #expect(AppDocumentBuilder.isChannel(a))
  }
}

@Suite @MainActor struct AppBridgeHostTests {
  @Test func requestsBeforeReadyAreRefused() async {
    let r = Recorder()
    r.bridge.handler = { _ in .object([:]) }
    r.bridge.attach()
    r.bridge.receive(request("c1", "state.get"))
    #expect(r.response("c1")?["error"]["code"].string == "not_ready")
    r.bridge.receive(request("c2", "ready"))
    await settle { r.response("c2") != nil }
    #expect(r.response("c2")?["ok"].bool == true)
    #expect(r.bridge.isReady)
    r.bridge.receive(request("c3", "state.get"))
    await settle { r.response("c3") != nil }
    #expect(r.response("c3")?["ok"].bool == true)
  }

  @Test func readyCallbackRunsAfterTheResponse() async {
    let r = Recorder()
    var readyAfter = -1
    r.bridge.handler = { _ in .object(["state": .null]) }
    r.bridge.onReady = { readyAfter = r.posted.count }
    r.bridge.attach()
    r.bridge.receive(request("c1", "ready"))
    await settle { readyAfter >= 0 }
    #expect(readyAfter == 1)
  }

  @Test func duplicateIdsInvalidRequestsAndHandlerErrors() async {
    let r = Recorder()
    r.bridge.handler = { request in
      if case .eventEmit = request { throw AppBridgeError(code: "denied", message: "nope") }
      if case .actionRequest = request { throw AppsFailure.message("boom") }
      return .null
    }
    r.bridge.attach()
    r.bridge.receive(request("c1", "ready"))
    await settle { r.bridge.isReady }
    r.bridge.receive(request("c1", "ready"))
    #expect(r.rejected.contains("duplicate_id"))
    r.bridge.receive(request("c2", "event.emit", .object(["name": .string("bad name")])))
    #expect(r.response("c2")?["error"]["code"].string == "invalid_request")
    r.bridge.receive(request("c3", "event.emit", .object(["name": .string("ok")])))
    await settle { r.response("c3") != nil }
    #expect(r.response("c3")?["error"] == .object(["code": .string("denied"), "message": .string("nope")]))
    r.bridge.receive(request("c4", "action.request", .object(["name": .string("go")])))
    await settle { r.response("c4") != nil }
    #expect(r.response("c4")?["error"]["code"].string == "handler_error")
    #expect(r.response("c4")?["error"]["message"].string == "boom")
  }

  @Test func inflightRequestsAreBounded() async {
    let r = Recorder()
    var gate: [CheckedContinuation<Void, Never>] = []
    r.bridge.handler = { request in
      if case .ready = request { return .null }
      await withCheckedContinuation { gate.append($0) }
      return .null
    }
    r.bridge.attach()
    r.bridge.receive(request("c1", "ready"))
    await settle { r.bridge.isReady }
    for i in 0..<AppBridgeProtocol.maxInflight { r.bridge.receive(request("c\(i + 10)", "state.get")) }
    await settle { gate.count == AppBridgeProtocol.maxInflight }
    r.bridge.receive(request("c99", "state.get"))
    #expect(r.response("c99")?["error"]["code"].string == "busy")
    gate.forEach { $0.resume() }
    await settle { r.bridge.inflightCount == 0 }
    #expect(r.bridge.inflightCount == 0)
  }

  @Test func missingHandlerIsUnsupportedAndDetachDropsLateResults() async {
    let r = Recorder()
    r.bridge.attach()
    r.bridge.receive(request("c1", "ready"))
    #expect(r.response("c1")?["error"]["code"].string == "unsupported")
    #expect(r.bridge.isReady)

    let late = Recorder()
    var resume: CheckedContinuation<Void, Never>?
    late.bridge.handler = { _ in
      await withCheckedContinuation { resume = $0 }
      return .null
    }
    late.bridge.attach()
    late.bridge.receive(request("c1", "ready"))
    await settle { resume != nil }
    late.bridge.detach()
    resume?.resume()
    await settle { false }
    #expect(late.posted.isEmpty)
    #expect(!late.bridge.isReady)
  }

  @Test func oversizedAndUnknownMessagesAreRejected() {
    let r = Recorder()
    r.bridge.attach()
    r.bridge.receive(text: "not json")
    var response = request("c1", "ready")
    response["kind"] = .string("response")
    response["ok"] = .bool(true)
    r.bridge.receive(response)
    #expect(r.rejected == ["envelope", "unknown_response"])
    #expect(r.posted.isEmpty)
    r.bridge.detach()
    r.bridge.receive(request("c2", "ready"))
    #expect(r.posted.isEmpty)
    #expect(!r.bridge.notify("theme", .object([:])))
  }
}
