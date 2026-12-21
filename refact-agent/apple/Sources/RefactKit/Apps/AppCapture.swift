import Foundation

// Host side of the DOM raster capture contract (features/Apps/appCapture.ts).
// The app document runs the bundled web `appCaptureRuntime`, which applies the
// redaction rules inside the sandbox; the host never takes WebKit snapshots and
// re-validates every reported field before anything leaves the device.

enum AppCaptureContract {
  static let method = "dom-raster"
  static let trust = "app-reported"
  static let format = "image/png"
  static let timeout: Duration = .seconds(15)
  static let pngPrefix = "data:image/png;base64,iVBORw0KGgo"
}

struct AppCaptureParams: Equatable, Sendable {
  var maxWidth = 1600
  var maxHeight = 1600
  var maxBytes = 6_000_000
  var redactSelectors: [String] = []

  private static func clamp(_ value: JSON, _ lo: Int, _ hi: Int, _ fallback: Int) -> Int {
    guard let v = value.double, v.isFinite else { return fallback }
    return Int(min(Double(hi), max(Double(lo), v.rounded(.down))))
  }

  /// `normalizeCaptureParams`.
  static func normalize(_ raw: JSON) -> AppCaptureParams {
    let p = raw.appsIsObject ? raw : .object([:])
    return AppCaptureParams(
      maxWidth: clamp(p["maxWidth"], 16, 4096, 1600),
      maxHeight: clamp(p["maxHeight"], 16, 4096, 1600),
      maxBytes: clamp(p["maxBytes"], 1024, 10_000_000, 6_000_000),
      redactSelectors: Array(
        p["redactSelectors"].array.compactMap(\.string).filter { AppsText.jsLength($0) <= 256 }
          .prefix(32)))
  }

  var json: JSON {
    .object([
      "maxWidth": .number(Double(maxWidth)), "maxHeight": .number(Double(maxHeight)),
      "maxBytes": .number(Double(maxBytes)), "redactSelectors": .array(redactSelectors.map(JSON.string)),
    ])
  }
}

struct AppCaptureResult: Equatable, Sendable {
  enum Status: String, Sendable { case ok, unsupported, error }

  let status: Status
  let format: String?
  let dataURL: String?
  let width: Double
  let height: Double
  let viewportWidth: Double
  let viewportHeight: Double
  let scale: Double
  let bytes: Int
  let partial: Bool
  let unsupported: [String]
  let masks: Double
  let elements: Double
  let reason: String?

  /// Everything except the image, as the web client uploads `{dataUrl, ...metadata}`.
  var metadata: JSON {
    var fields: [String: JSON] = [
      "status": .string(status.rawValue), "method": .string(AppCaptureContract.method),
      "trust": .string(AppCaptureContract.trust), "format": format.map(JSON.string) ?? .null,
      "width": .number(width), "height": .number(height), "viewportWidth": .number(viewportWidth),
      "viewportHeight": .number(viewportHeight), "scale": .number(scale), "bytes": .number(Double(bytes)),
      "partial": .bool(partial), "unsupported": .array(unsupported.map(JSON.string)),
      "masks": .number(masks), "elements": .number(elements),
    ]
    if let reason { fields["reason"] = .string(reason) }
    return .object(fields)
  }

  /// `parseAppCaptureResult`, plus decoding the PNG header so the reported size
  /// must match the image actually returned.
  static func parse(_ value: JSON, params: AppCaptureParams = AppCaptureParams()) -> AppCaptureResult? {
    guard value.appsIsObject, let status = value["status"].string.flatMap(Status.init(rawValue:))
    else { return nil }
    func num(_ key: String, _ hi: Double) -> Double? {
      guard let v = value[key].double, v.isFinite, v >= 0, v <= hi else { return nil }
      return v
    }
    guard let width = num("width", Double(params.maxWidth)),
      let height = num("height", Double(params.maxHeight)),
      let vw = num("viewportWidth", 100_000), let vh = num("viewportHeight", 100_000),
      let scale = num("scale", 1), let masks = num("masks", 100_000),
      let elements = num("elements", 10_000_000)
    else { return nil }
    let unsupported = Array(value["unsupported"].array.compactMap(\.string).map { AppsText.jsPrefix($0, 64) }.prefix(64))
    let reason = value["reason"].string.map { AppsText.jsPrefix($0, 500) }
    let partial = value["partial"] == .bool(true) || !unsupported.isEmpty
    func make(format: String?, dataURL: String?, bytes: Int) -> AppCaptureResult {
      AppCaptureResult(
        status: status, format: format, dataURL: dataURL, width: width, height: height,
        viewportWidth: vw, viewportHeight: vh, scale: scale, bytes: bytes, partial: partial,
        unsupported: unsupported, masks: masks, elements: elements, reason: reason)
    }
    guard status == .ok else { return make(format: nil, dataURL: nil, bytes: 0) }
    guard let dataURL = value["dataUrl"].string, dataURL.hasPrefix(AppCaptureContract.pngPrefix),
      value["format"].string == AppCaptureContract.format, let bytes = base64Bytes(dataURL),
      bytes > 0, bytes <= params.maxBytes, width >= 1, height >= 1,
      let size = pngSize(dataURL), Double(size.width) == width, Double(size.height) == height
    else { return nil }
    return make(format: AppCaptureContract.format, dataURL: dataURL, bytes: bytes)
  }

  static func base64Bytes(_ dataURL: String) -> Int? {
    guard let comma = dataURL.firstIndex(of: ","), dataURL[..<comma].hasSuffix(";base64") else { return nil }
    let body = dataURL.utf8[dataURL.utf8.index(after: comma)...]
    guard body.count % 4 == 0 else { return nil }
    let pad = body.reversed().prefix(while: { $0 == 61 }).count
    guard pad <= 2,
      body.dropLast(pad).allSatisfy({
        (65...90).contains($0) || (97...122).contains($0) || (48...57).contains($0) || $0 == 43 || $0 == 47
      })
    else { return nil }
    return body.count / 4 * 3 - pad
  }

  static func pngSize(_ dataURL: String) -> (width: UInt32, height: UInt32)? {
    guard let comma = dataURL.firstIndex(of: ",") else { return nil }
    let head = String(dataURL[dataURL.index(after: comma)...].prefix(32))
    guard let data = Data(base64Encoded: head), data.count >= 24 else { return nil }
    let b = [UInt8](data)
    guard b[0..<8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A], b[12..<16] == [0x49, 0x48, 0x44, 0x52]
    else { return nil }
    let be = { (i: Int) in b[i..<(i + 4)].reduce(UInt32(0)) { $0 << 8 | UInt32($1) } }
    return (be(16), be(20))
  }
}

/// The web `appCaptureRuntime` shipped as `appCapture.js`. Anything that is not a
/// single plain declaration is refused, which disables capture (fail closed).
enum AppCaptureRuntimeSource {
  static let resourceName = "appCapture"
  static let signature = "async function appCaptureRuntime("

  static let bundled: String? = load(bundle: .main)

  static func load(bundle: Bundle) -> String? {
    guard let url = bundle.url(forResource: resourceName, withExtension: "js"),
      let text = try? String(contentsOf: url, encoding: .utf8)
    else { return nil }
    return validate(text)
  }

  static func validate(_ text: String) -> String? {
    var source = text.trimmingCharacters(in: .whitespacesAndNewlines)
    while source.hasSuffix(";") { source = String(source.dropLast()).trimmingCharacters(in: .whitespacesAndNewlines) }
    let lower = source.lowercased()
    guard source.hasPrefix(signature), source.hasSuffix("}"), source.utf8.count <= 200_000,
      !lower.contains("</script"), !lower.contains("<!--"), !lower.contains("sourcemappingurl"),
      !source.contains("fetch("), !source.contains("XMLHttpRequest"), !source.contains("postMessage")
    else { return nil }
    return source
  }
}
