#if os(iOS) || os(watchOS)
import WatchConnectivity

@MainActor final class CompanionSession: NSObject, CompanionTransport, WCSessionDelegate {
  private let session = WCSession.isSupported() ? WCSession.default : nil
  private var activating = false
  var onEvent: ((CompanionEvent) -> Void)?

  var isAvailable: Bool {
    guard let session, session.activationState == .activated else { return false }
    #if os(iOS)
      return session.isPaired && session.isWatchAppInstalled
    #else
      return session.isCompanionAppInstalled
    #endif
  }

  var receivedContext: [String: Any] { session?.receivedApplicationContext ?? [:] }

  func activate() {
    guard let session, !activating, session.activationState == .notActivated else { return }
    activating = true
    session.delegate = self
    session.activate()
  }

  func updateApplicationContext(_ context: [String: [String]]) throws {
    try session?.updateApplicationContext(context)
  }

  // WCSession delivers callbacks off-main. Read the latest context on main, not a queued copy.
  private nonisolated func notify(_ event: CompanionEvent = .changed) {
    Task { @MainActor [weak self] in self?.onEvent?(event) }
  }

  nonisolated func session(
    _ session: WCSession, activationDidCompleteWith activationState: WCSessionActivationState,
    error: Error?
  ) {
    let failed = error != nil || activationState != .activated
    Task { @MainActor [weak self] in
      self?.activating = false
      self?.onEvent?(failed ? .activationFailed : .changed)
    }
  }

  nonisolated func sessionReachabilityDidChange(_ session: WCSession) { notify() }

  #if os(iOS)
    nonisolated func session(_ session: WCSession, didReceiveMessageData messageData: Data,
      replyHandler: @escaping (Data) -> Void) {
      Task { @MainActor [weak self] in
        guard self?.isAvailable == true else {
          replyHandler(Data([WatchPreviewIssue.unavailable.rawValue]))
          return
        }
        replyHandler(await PhonePreviewRenderer.shared.respond(messageData))
      }
    }

    nonisolated func sessionDidBecomeInactive(_ session: WCSession) {
      Task { @MainActor in PhonePreviewRenderer.shared.stop() }
      notify()
    }
    nonisolated func sessionDidDeactivate(_ session: WCSession) { notify(.deactivated) }
    nonisolated func sessionWatchStateDidChange(_ session: WCSession) { notify() }
  #else
    nonisolated func sessionCompanionAppInstalledDidChange(_ session: WCSession) { notify() }
    nonisolated func session(
      _ session: WCSession, didReceiveApplicationContext applicationContext: [String: Any]
    ) { notify() }
  #endif
}
#endif
