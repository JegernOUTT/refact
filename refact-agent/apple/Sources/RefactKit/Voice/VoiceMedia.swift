#if os(iOS) || os(macOS)
  import SwiftUI
  import WebKit

  // WebKit provides the system WebRTC stack. Only SDP and media controls cross this bridge;
  // the API origin, credentials, task decisions and transcript stay in Swift.
  @MainActor
  final class VoiceMedia: NSObject, WKNavigationDelegate, WKUIDelegate, WKScriptMessageHandler {
    private static let origin = URL(string: "https://voice.refact.invalid/")!
    private var initialLoad = true
    private var permissionPending = true
    private var closed = false
    let view: WKWebView
    var offer: ((String) -> Void)?
    var connected: (() -> Void)?
    var failed: ((VoiceFailure) -> Void)?

    override init() {
      let config = WKWebViewConfiguration()
      config.websiteDataStore = .nonPersistent()
      config.preferences.javaScriptCanOpenWindowsAutomatically = false
      config.mediaTypesRequiringUserActionForPlayback = []
      config.allowsAirPlayForMediaPlayback = false
      #if os(iOS)
        config.allowsInlineMediaPlayback = true
        config.allowsPictureInPictureMediaPlayback = false
      #endif
      view = WKWebView(frame: .zero, configuration: config)
      super.init()
      view.uiDelegate = self
      view.navigationDelegate = self
      view.configuration.userContentController.add(self, name: "voice")
    }

    func load() {
      guard !closed, initialLoad else { return }
      view.loadHTMLString(Self.document, baseURL: Self.origin)
    }

    func close() {
      guard !closed else { return }
      closed = true
      offer = nil
      connected = nil
      failed = nil
      view.configuration.userContentController.removeAllScriptMessageHandlers()
      view.stopLoading()
      view.evaluateJavaScript("window.hangup?.()", completionHandler: nil)
      view.setMicrophoneCaptureState(.none, completionHandler: nil)
      view.pauseAllMediaPlayback(completionHandler: nil)
    }

    func answer(_ sdp: String) async throws {
      guard !closed else { throw CancellationError() }
      do {
        _ = try await view.callAsyncJavaScript(
          "await peer.setRemoteDescription({type:'answer', sdp});", arguments: ["sdp": sdp],
          in: nil, contentWorld: .page)
      } catch { throw VoiceFailure.media }
    }

    func mute(mic: Bool, speaker: Bool) {
      guard !closed else { return }
      view.callAsyncJavaScript(
        "input.enabled = !mic; audio.muted = speaker;", arguments: ["mic": mic, "speaker": speaker],
        in: nil, in: .page
      ) { [weak self] result in
        if case .failure = result { self?.failed?(.media) }
      }
    }

    func webView(
      _ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction,
      preferences: WKWebpagePreferences
    ) async -> (WKNavigationActionPolicy, WKWebpagePreferences) {
      let url = navigationAction.request.url
      guard !closed, initialLoad, navigationAction.targetFrame?.isMainFrame == true,
        url == Self.origin || url?.absoluteString == "about:blank"
      else { return (.cancel, preferences) }
      initialLoad = false
      return (.allow, preferences)
    }

    func webView(
      _ webView: WKWebView, decideMediaCapturePermissionsFor origin: WKSecurityOrigin,
      initiatedBy frame: WKFrameInfo, type: WKMediaCaptureType
    ) async -> WKPermissionDecision {
      guard !closed, permissionPending, !initialLoad, frame.isMainFrame, webView === view,
        type == .microphone, origin.protocol == "https", origin.host == Self.origin.host
      else { return .deny }
      permissionPending = false
      return .grant
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) { failed?(.media) }

    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
      guard !closed, message.webView === view, message.frameInfo.isMainFrame,
        message.frameInfo.securityOrigin.host == Self.origin.host,
        let data = message.body as? [String: String]
      else { return }
      switch data["type"] {
      case "offer":
        guard let sdp = data["sdp"] else { failed?(.invalid); return }
        offer?(sdp)
      case "connected": connected?()
      case "microphone": failed?(.microphone)
      case "playback": failed?(.playback)
      case "disconnected": failed?(.disconnected)
      default: failed?(.media)
      }
    }

    private static let document = #"""
      <!doctype html><meta charset="utf-8">
      <meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline'; media-src blob:; base-uri 'none'; form-action 'none'">
      <body><audio autoplay playsinline></audio><script>
      'use strict';
      const audio = document.querySelector('audio');
      let peer, channel, stream, input, output, closed = false, offered = false;
      function send(type, extra = {}) {
        if (!closed) window.webkit.messageHandlers.voice.postMessage({type, ...extra});
      }
      window.hangup = () => {
        closed = true;
        stream?.getTracks().forEach(track => track.stop());
        output?.stop();
        audio.pause(); audio.srcObject = null;
        channel?.close(); peer?.close();
      };
      function fail(reason) {
        if (closed) return;
        send(reason); window.hangup();
      }
      window.addEventListener('pagehide', window.hangup);
      async function start() {
        if (!window.isSecureContext || !window.RTCPeerConnection || !navigator.mediaDevices?.getUserMedia)
          return fail('unsupported');
        try {
          stream = await navigator.mediaDevices.getUserMedia({audio:{echoCancellation:true}, video:false});
        } catch { return fail('microphone'); }
        if (closed) return window.hangup();
        if (stream.getAudioTracks().length !== 1) return fail('microphone');
        input = stream.getAudioTracks()[0];
        input.onended = input.onmute = () => fail('microphone');
        peer = new RTCPeerConnection({iceServers:[]});
        peer.onconnectionstatechange = () => {
          if (peer.connectionState === 'connected') send('connected');
          if (['disconnected','failed','closed'].includes(peer.connectionState)) fail('disconnected');
        };
        peer.ontrack = ({track}) => {
          if (closed || output || track.kind !== 'audio') return track.stop();
          output = track;
          output.onended = () => fail('disconnected');
          audio.onerror = () => fail('playback');
          audio.srcObject = new MediaStream([output]);
          audio.play().catch(() => fail('playback'));
        };
        peer.addTrack(input, stream);
        channel = peer.createDataChannel('oai-events');
        channel.onclose = channel.onerror = () => fail('disconnected');
        await peer.setLocalDescription(await peer.createOffer());
        function gather() {
          if (closed || offered || peer.iceGatheringState !== 'complete') return;
          offered = true;
          send('offer', {sdp:peer.localDescription.sdp});
        }
        peer.onicegatheringstatechange = gather;
        gather();
      }
      start().catch(() => fail('media'));
      </script>
      """#
  }

  #if os(macOS)
    struct VoiceMediaView: NSViewRepresentable {
      let media: VoiceMedia
      func makeNSView(context: Context) -> WKWebView { media.view }
      func updateNSView(_ view: WKWebView, context: Context) {}
    }
  #else
    struct VoiceMediaView: UIViewRepresentable {
      let media: VoiceMedia
      func makeUIView(context: Context) -> WKWebView { media.view }
      func updateUIView(_ view: WKWebView, context: Context) {}
    }
  #endif
#endif
