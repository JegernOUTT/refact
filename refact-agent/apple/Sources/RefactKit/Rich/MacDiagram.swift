#if os(macOS)
import SwiftUI
import WebKit

enum MacDiagram {
  static func canFreeze(_ document: RichSVGDocument) -> Bool {
    guard let aspect = document.aspectRatio, (0.01...100).contains(aspect) else { return false }
    return document.markup.range(of: #"<animate|<set\b|<style\b|animation\s*:|transition\s*:"#,
      options: [.regularExpression, .caseInsensitive]) == nil
  }

  @MainActor static func snapshot(_ document: RichSVGDocument, dark: Bool) async throws -> NSImage {
    guard let aspect = document.aspectRatio, aspect.isFinite, (0.01...100).contains(aspect) else {
      throw RichMermaidFailure.output("unsupported diagram size")
    }
    let width = min(document.width, 1200, aspect * 1200)
    let frame = NSRect(x: 0, y: 0, width: width.rounded(.up), height: (width / aspect).rounded(.up))
    let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
    window.appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
    let web = RichWebFactory.webView(mode: .drawing)
    let coordinator = RichWebCoordinator()
    coordinator.continuous = false
    web.navigationDelegate = coordinator
    web.uiDelegate = coordinator
    window.contentView = web
    defer {
      RichWebView.dismantle(web, coordinator)
      window.contentView = nil
    }
    var measured = false
    coordinator.onHeight = { measured = $0 > 0 }
    coordinator.load(RichSandboxDocument.drawing(document), key: "diagram", into: web)
    let deadline = ContinuousClock.now.advanced(by: .seconds(8))
    while !measured {
      guard ContinuousClock.now < deadline else { throw RichMermaidFailure.output("drawing timed out") }
      try await Task.sleep(for: .milliseconds(40))
    }
    let labels = try await web.callAsyncJavaScript("""
      const svg = document.querySelector('svg');
      if (!svg || !svg.getBoundingClientRect().width) throw new Error('Empty diagram');
      return Array.from(svg.querySelectorAll('text,foreignObject')).map(n => n.textContent).join(', ').slice(0,4096);
      """, arguments: [:], in: nil, contentWorld: RichWebCoordinator.world)
    try Task.checkCancellation()
    let image = try await web.takeSnapshot(configuration: nil)
    image.accessibilityDescription = labels as? String
    return image
  }
}
#endif
