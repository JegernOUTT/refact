#if os(iOS) || os(macOS)
  import SwiftUI

  struct VoiceCallButton: View {
    let api: APIClient
    @ObservedObject var bus: EventBus
    let chatID: String
    @State private var call: VoiceCall?

    var body: some View {
      Button {
        call = VoiceCall(api: api, bus: bus, chatID: chatID)
      } label: {
        Label("Voice call", systemImage: "waveform.circle").labelStyle(.iconOnly)
          #if os(macOS)
            .frame(minWidth: 28, minHeight: 28).contentShape(Rectangle())
          #endif
      }
      .help("Voice call")
      .accessibilityLabel("Voice call")
      .disabled(bus.status != "connected")
      .sheet(item: $call) { session in VoiceCallSheet(call: session) }
      .onChange(of: chatID) { close() }
      .onChange(of: ObjectIdentifier(bus)) { close() }
      .onChange(of: ObjectIdentifier(api.session)) { close() }
      .onChange(of: api.baseURL) { close() }
      .onChange(of: api.account) { close() }
      .onChange(of: bus.status) { _, status in
        if status != "connected" { call?.stop(VoiceFailure.disconnected.message) }
      }
      .onDisappear { close() }
    }

    private func close() {
      call?.stop()
      call = nil
    }
  }

  private struct VoiceCallSheet: View {
    @ObservedObject var call: VoiceCall
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
      VStack(spacing: 16) {
        HStack {
          Label("Voice call", systemImage: "waveform").font(.headline)
          Spacer()
          if call.phase == .idle {
            Button("Close") { dismiss() }.keyboardShortcut(.cancelAction)
          }
        }
        ScrollView {
          VStack(spacing: 14) {
            if call.phase == .idle {
              Image(systemName: "waveform.circle.fill").font(.system(size: 54)).foregroundStyle(.tint)
              Text("Talk in this chat").font(.title2.bold())
              Text("Start call turns on your microphone and sends audio to OpenAI through Codex voice. Refact saves transcripts in this chat.")
              Text("Review each proposed task before sending it to chat. Chat answers aren’t sent back to voice.")
                .foregroundStyle(.secondary)
              if let error = call.error { Text(verbatim: error).foregroundStyle(.red) }
            } else {
              if call.phase != .live { ProgressView() }
              Label(call.phase.rawValue, systemImage: call.micMuted ? "mic.slash.fill" : "mic.fill")
                .font(.title3.weight(.medium))
              if let notice = call.notice { Text(verbatim: notice).foregroundStyle(.secondary) }
              if let task = call.pending { review(task) }
              ForEach(["user", "assistant"], id: \.self) { role in
                if let text = call.captions[role], !text.isEmpty {
                  VStack(alignment: .leading, spacing: 5) {
                    Text(role == "user" ? "You" : "Voice").font(.caption.bold()).foregroundStyle(.secondary)
                    Text(verbatim: text).multilineTextAlignment(.leading)
                  }.frame(maxWidth: .infinity, alignment: .leading)
                }
              }
            }
          }.frame(maxWidth: .infinity).multilineTextAlignment(.center).padding(.vertical)
        }
        .scrollBounceBehavior(.basedOnSize)
        .defaultScrollAnchor(.center, for: .alignment)
        if call.phase == .idle {
          Button("Start call", systemImage: "phone.fill") { call.start() }
            .disabled(scenePhase != .active).buttonStyle(.borderedProminent).controlSize(.large)
        } else {
          if call.phase == .live {
            HStack {
              Button(call.micMuted ? "Unmute" : "Mute", systemImage: call.micMuted ? "mic.slash" : "mic") {
                call.toggleMic()
              }
              Button(call.speakerMuted ? "Sound on" : "Sound off",
                     systemImage: call.speakerMuted ? "speaker.slash" : "speaker.wave.2") {
                call.toggleSpeaker()
              }
            }.buttonStyle(.bordered)
          }
          Button("End call", systemImage: "phone.down.fill", role: .destructive) {
            call.stop()
            if call.error == nil { dismiss() }
          }.buttonStyle(.borderedProminent).controlSize(.large).keyboardShortcut(.cancelAction)
        }
      }
      .padding(24)
      .background(alignment: .topLeading) {
        if let media = call.media {
          VoiceMediaView(media: media).id(ObjectIdentifier(media))
            .frame(width: 1, height: 1).accessibilityHidden(true).allowsHitTesting(false)
            .onAppear { media.load() }
        }
      }
      #if os(macOS)
        .frame(width: 420, height: 490)
      #else
        .presentationDetents(call.phase == .idle ? [.medium, .large] : [.large])
      #endif
      .onChange(of: scenePhase, initial: true) { _, phase in call.focus(phase) }
      .onDisappear { call.stop() }
    }

    private func review(_ request: VoiceRequest) -> some View {
      VStack(alignment: .leading, spacing: 10) {
        Text("Send this request to chat?").font(.headline)
        Text(verbatim: request.text).textSelection(.enabled).multilineTextAlignment(.leading)
        Text("This may run commands or use tools under this chat’s permissions. Ending the call won’t cancel sent work.")
          .font(.caption).foregroundStyle(.secondary).multilineTextAlignment(.leading)
        HStack {
          Button("Decline") { call.decide(request, send: false) }.buttonStyle(.bordered)
          Spacer()
          Button("Send to chat") { call.decide(request, send: true) }.buttonStyle(.borderedProminent)
        }.disabled(call.phase != .live)
      }.padding().background(.quaternary, in: RoundedRectangle(cornerRadius: 12))
    }
  }
#endif
