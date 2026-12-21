import Foundation

#if canImport(AppKit)
  import AppKit
#elseif canImport(UIKit) && !os(watchOS)
  import UIKit
#endif

/// Paste bodies within the engine's `clipboard/paste` limits, as `boundedClipboardPaste` does: text and
/// html each at most 60,000 characters (Unicode scalars) and the JSON body at most 64 KiB. Html that does
/// not fit is dropped and text is shortened; `reduced` says so.
enum BrowserClipboard {
  static func encodedSize(_ body: [String: JSON]) -> Int {
    (try? JSONEncoder().encode(JSON.object(body)).count) ?? Int.max
  }

  static func scalarPrefix(_ text: String, limit: Int) -> (text: String, complete: Bool) {
    let scalars = text.unicodeScalars
    guard scalars.count > limit else { return (text, true) }
    var view = String.UnicodeScalarView()
    view.append(contentsOf: scalars.prefix(limit))
    return (String(view), false)
  }

  static func boundedPaste(target: [String: JSON], text: String, html: String?) -> (
    body: [String: JSON], reduced: Bool
  )? {
    let head = scalarPrefix(text, limit: BrowserWire.clipboardPasteMaxChars)
    var reduced = !head.complete
    let plain = head.text
    func body(_ text: String, html: String? = nil) -> [String: JSON] {
      var fields = target
      fields["text"] = .string(text)
      if let html { fields["html"] = .string(html) }
      return fields
    }
    if let html, !html.isEmpty {
      let rich = body(plain, html: html)
      if scalarPrefix(html, limit: BrowserWire.clipboardPasteMaxChars).complete,
        encodedSize(rich) <= BrowserWire.clipboardBodyMaxBytes
      {
        return (rich, reduced)
      }
      reduced = true
    }
    guard !plain.isEmpty else { return nil }
    if encodedSize(body(plain)) <= BrowserWire.clipboardBodyMaxBytes { return (body(plain), reduced) }
    let scalars = Array(plain.unicodeScalars)
    var low = 0
    var high = scalars.count
    func prefix(_ count: Int) -> String {
      var view = String.UnicodeScalarView()
      view.append(contentsOf: scalars[0..<count])
      return String(view)
    }
    while low < high {
      let mid = (low + high + 1) / 2
      if encodedSize(body(prefix(mid))) <= BrowserWire.clipboardBodyMaxBytes {
        low = mid
      } else {
        high = mid - 1
      }
    }
    return low > 0 ? (body(prefix(low)), true) : nil
  }
}

/// The system pasteboard, touched only from explicit copy and paste actions.
@MainActor
enum BrowserPasteboard {
  static func write(text: String?, html: String?) {
    #if canImport(AppKit)
      let board = NSPasteboard.general
      board.clearContents()
      if let html { board.setString(html, forType: .html) }
      if let text { board.setString(text, forType: .string) }
    #elseif canImport(UIKit) && !os(watchOS)
      var item: [String: Any] = [:]
      if let text { item["public.utf8-plain-text"] = text }
      if let html { item["public.html"] = html }
      UIPasteboard.general.items = [item]
    #endif
  }

  static func read(includeHTML: Bool) -> (text: String?, html: String?) {
    #if canImport(AppKit)
      let board = NSPasteboard.general
      return (board.string(forType: .string), includeHTML ? board.string(forType: .html) : nil)
    #elseif canImport(UIKit) && !os(watchOS)
      let board = UIPasteboard.general
      let html = includeHTML ? (board.value(forPasteboardType: "public.html") as? String) : nil
      return (board.string, html)
    #else
      return (nil, nil)
    #endif
  }
}
