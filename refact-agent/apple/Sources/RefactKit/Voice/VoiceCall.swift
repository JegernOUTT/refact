#if os(iOS) || os(macOS)
  import AVFoundation
  import SwiftUI

  @MainActor
  final class VoiceCall: ObservableObject, Identifiable {
    enum Phase: String {
      case idle = "Voice call", checking = "Checking chat…", permission = "Checking microphone…"
      case connecting = "Connecting…", live = "Connected"
    }

    private static weak var owner: VoiceCall?
    @Published private(set) var phase = Phase.idle
    @Published private(set) var media: VoiceMedia?
    @Published private(set) var micMuted = false
    @Published private(set) var speakerMuted = false
    @Published private(set) var captions = [String: String]()
    @Published private(set) var pending: VoiceRequest?
    @Published private(set) var notice: String?
    @Published private(set) var error: String?
    private var chat: Task<Void, Never>?
    private var permission: Task<Void, Never>?
    private var stream: Task<Void, Never>?
    private var reply: Task<Void, Never>?
    private var deadline: Task<Void, Never>?
    private var target: VoiceTarget?
    private var sending = false
    private let api: APIClient
    private let bus: EventBus
    private let chatID: String
    private let askPermission: @MainActor () async -> Bool

    init(
      api: APIClient, bus: EventBus, chatID: String,
      askPermission: @escaping @MainActor () async -> Bool = { await AVCaptureDevice.requestAccess(for: .audio) }
    ) {
      self.askPermission = askPermission
      self.api = api
      self.bus = bus
      self.chatID = chatID
    }

    private var active = false
    private var awaitingFocus = false

    func focus(_ phase: ScenePhase) {
      active = phase == .active
      guard self.phase != .idle else { return }
      if active && awaitingFocus {
        awaitingFocus = false
        connect()
      } else if !active && (phase == .background || self.phase != .permission) {
        stop("Voice stopped when the call lost focus.")
      }
    }

    func start() {
      guard active, phase == .idle else { return }
      guard bus.status == "connected" else { error = VoiceFailure.disconnected.message; return }
      guard Self.owner == nil else { error = "End the other voice call first."; return }
      do { try VoiceTarget.checkAccess(api) } catch { self.error = VoiceFailure.describe(error); return }
      Self.owner = self
      error = nil
      phase = .checking
      timeLimit()
      chat = Task { [weak self, api, bus, chatID] in
        var state = ChatState(chatID: chatID)
        do {
          for try await frame in bus.events(ChatWire.topic, chatID: chatID) {
            guard !Task.isCancelled, let self else { return }
            guard state.receive(frame) == .none else { throw VoiceFailure.chat }
            let current = try VoiceTarget(state: state, account: api.account)
            if let target = self.target {
              guard current == target else { throw VoiceFailure.chat }
            } else {
              self.target = current
              self.requestMicrophone()
            }
          }
          if !Task.isCancelled { self?.stop(VoiceFailure.disconnected.message) }
        } catch {
          if !Task.isCancelled { self?.stop(VoiceFailure.describe(error)) }
        }
      }
    }

    private func timeLimit() {
      deadline?.cancel()
      deadline = Task { [weak self] in
        do { try await Task.sleep(for: .seconds(30)) } catch { return }
        if !Task.isCancelled { self?.stop(VoiceFailure.timeout.message) }
      }
    }

    private func requestMicrophone() {
      phase = .permission
      deadline?.cancel()
      permission = Task { [weak self, askPermission] in
        guard !Task.isCancelled else { return }
        let allowed = await askPermission()
        guard !Task.isCancelled, let self else { return }
        guard allowed else { self.stop(VoiceFailure.microphone.message); return }
        guard self.bus.status == "connected" else { self.stop(VoiceFailure.disconnected.message); return }
        if self.active { self.connect() } else {
          self.awaitingFocus = true
          self.timeLimit()
        }
      }
    }

    private func connect() {
      phase = .connecting
      timeLimit()
      let peer = VoiceMedia()
      peer.failed = { [weak self] failure in self?.stop(failure.message) }
      peer.offer = { [weak self] sdp in self?.subscribe(sdp) }
      peer.connected = { [weak self] in
        self?.deadline?.cancel()
        self?.phase = .live
      }
      media = peer
    }

    private func subscribe(_ sdp: String) {
      guard let target, stream == nil, phase == .connecting else { stop(VoiceFailure.invalid.message); return }
      stream = Task { [weak self, api] in
        do {
          let request = try target.subscribe(api: api, sdp: sdp)
          try await VoiceStream.run(api: api, request: request) { [weak self] event in
            guard let self, !Task.isCancelled, let media = self.media else { throw CancellationError() }
            switch event {
            case .answer(let answer): try await media.answer(answer)
            case .transcript(let role, let text): self.captions[role] = text
            case .review(let task):
              guard self.pending == nil else { throw VoiceFailure.invalid }
              self.pending = task
              self.notice = nil
            }
          }
        } catch {
          if !Task.isCancelled { self?.stop(VoiceFailure.describe(error)) }
        }
      }
    }

    func decide(_ request: VoiceRequest, send: Bool) {
      guard phase == .live, pending == request, reply == nil, bus.status == "connected" else { return }
      pending = nil
      sending = send
      notice = send ? "Sending to chat…" : "Declining…"
      reply = Task { [weak self, api, bus, chatID] in
        guard !Task.isCancelled else { return }
        do {
          if send {
            try await ChatStore(api: api, bus: bus, chatID: chatID).send(request.text)
            guard !Task.isCancelled else { return }
            self?.sending = false
            self?.notice = "Queued in chat. Results stay in Refact."
          }
          _ = try await api.response(
            "v1/voice/call/reply", method: "POST", body: request.reply(send ? .keepPrivate : .declined))
          guard !Task.isCancelled else { return }
          self?.reply = nil
          if !send { self?.notice = "Request declined." }
        } catch {
          if !Task.isCancelled { self?.stop(VoiceFailure.describe(error)) }
        }
      }
    }

    func toggleMic() {
      micMuted.toggle()
      media?.mute(mic: micMuted, speaker: speakerMuted)
    }

    func toggleSpeaker() {
      speakerMuted.toggle()
      media?.mute(mic: micMuted, speaker: speakerMuted)
    }

    func stop(_ message: String? = nil) {
      for task in [chat, permission, stream, deadline, reply] { task?.cancel() }
      chat = nil
      permission = nil
      stream = nil
      deadline = nil
      reply = nil
      media?.close()
      media = nil
      if Self.owner === self { Self.owner = nil }
      phase = .idle
      awaitingFocus = false
      target = nil
      pending = nil
      captions.removeAll()
      micMuted = false
      speakerMuted = false
      notice = nil
      error = sending ? "Send not confirmed. Check this chat before sending again." : message
      sending = false
    }
  }
#endif
