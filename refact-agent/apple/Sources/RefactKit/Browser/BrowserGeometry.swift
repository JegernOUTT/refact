import CoreGraphics
import Foundation

/// Pane and frame geometry, mirroring `browserPane.ts`, `shell/zoomMath.ts`, `projectBrowserFrame.ts`
/// (framePosition, frameGeometry) and the engine's `validate_pane`.
enum BrowserGeometry {
  static let minPaneSide = 120.0
  static let maxPaneSide = 4096.0
  static let maxPaneAspect = 6.0
  static let minDeviceScaleFactor = 0.25
  static let maxDeviceScaleFactor = 10.0
  static let maxRasterSide = 8192.0
  static let zoomSteps: [Double] = [
    0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2, 2.5, 3, 4, 5,
  ]
  static let defaultZoom = 1.0
  private static let edge = 1 - 1e-6

  /// `clampPaneSize`: each side within 120...4096 CSS px (and within `bounds` when known), aspect <= 6:1.
  static func clampPaneSize(width: Double, height: Double, bounds: CGSize? = nil) -> (
    width: Double, height: Double
  ) {
    func side(_ value: Double, _ bound: Double) -> Double {
      min(maxPaneSide, max(minPaneSide, (bound > 0 ? min(value, bound) : value).rounded(.toNearestOrAwayFromZero)))
    }
    var w = side(width, Double(bounds?.width ?? 0))
    var h = side(height, Double(bounds?.height ?? 0))
    if w > h * maxPaneAspect {
      w = h * maxPaneAspect
    } else if h > w * maxPaneAspect {
      h = w * maxPaneAspect
    }
    return (w, h)
  }

  /// The device scale factor a pane asks for: the display scale within 1...2, as the web does.
  static func paneScale(_ displayScale: Double) -> Double {
    min(2, max(1, displayScale.isFinite && displayScale > 0 ? displayScale : 1))
  }

  /// `paneDeviceMetrics`: the CSS viewport and scale a zoomed pane renders at.
  static func paneDeviceMetrics(_ pane: BrowserFrameViewport, zoom: Double) -> BrowserFrameViewport {
    BrowserFrameViewport(
      width: (pane.width / zoom).rounded(.toNearestOrAwayFromZero),
      height: (pane.height / zoom).rounded(.toNearestOrAwayFromZero),
      deviceScaleFactor: pane.deviceScaleFactor * zoom)
  }

  static func fitsPane(_ metrics: BrowserFrameViewport) -> Bool {
    let small = min(metrics.width, metrics.height)
    let large = max(metrics.width, metrics.height)
    let scale = metrics.deviceScaleFactor
    return small >= minPaneSide && large <= maxPaneSide && large <= maxPaneAspect * small
      && scale >= minDeviceScaleFactor && scale <= maxDeviceScaleFactor && large * scale <= maxRasterSide
  }

  enum ZoomAction: Sendable { case zoomIn, zoomOut, reset }

  static func stepZoom(_ zoom: Double, _ action: ZoomAction) -> Double {
    switch action {
    case .reset: return defaultZoom
    case .zoomIn: return zoomSteps.first { $0 > zoom } ?? 5
    case .zoomOut: return zoomSteps.last { $0 < zoom } ?? zoomSteps[0]
    }
  }

  /// `clampPaneZoom`: the nearest zoom toward 100% whose device metrics the engine accepts.
  static func clampPaneZoom(_ pane: BrowserFrameViewport, requested: Double) -> Double {
    var candidate = requested.isFinite ? min(5, max(zoomSteps[0], requested)) : defaultZoom
    while candidate != defaultZoom {
      if fitsPane(paneDeviceMetrics(pane, zoom: candidate)) { return candidate }
      candidate = stepZoom(candidate, candidate < defaultZoom ? .zoomIn : .zoomOut)
    }
    return defaultZoom
  }

  /// `samePaneSize`: the same CSS size and the same float32 scale.
  static func samePaneSize(_ a: BrowserFrameViewport, _ b: BrowserFrameViewport) -> Bool {
    a.width == b.width && a.height == b.height
      && Float(a.deviceScaleFactor) == Float(b.deviceScaleFactor)
  }

  /// Where a raster of `width`x`height` is drawn aspect-fit and centered in `bounds`.
  static func fittedRect(width: Double, height: Double, in bounds: CGRect) -> CGRect {
    guard width > 0, height > 0, bounds.width > 0, bounds.height > 0 else { return .null }
    let scale = min(Double(bounds.width) / width, Double(bounds.height) / height)
    let w = width * scale
    let h = height * scale
    return CGRect(
      x: Double(bounds.minX) + (Double(bounds.width) - w) / 2,
      y: Double(bounds.minY) + (Double(bounds.height) - h) / 2, width: w, height: h)
  }

  /// `framePosition`: the page point (CSS px) under `point` of an aspect-fit frame drawn in `bounds`;
  /// `clamp` pins points outside the drawn frame to its edge, otherwise they map to nil.
  static func framePosition(
    width: Double, height: Double, viewport: BrowserFrameViewport, bounds: CGRect, point: CGPoint,
    clamp: Bool = false
  ) -> CGPoint? {
    guard width > 0, height > 0 else { return nil }
    let scale = min(Double(bounds.width) / width, Double(bounds.height) / height)
    let w = width * scale
    let h = height * scale
    guard w > 0, h > 0 else { return nil }
    var x = Double(point.x) - Double(bounds.minX) - (Double(bounds.width) - w) / 2
    var y = Double(point.y) - Double(bounds.minY) - (Double(bounds.height) - h) / 2
    if clamp {
      x = min(max(x, 0), w * edge)
      y = min(max(y, 0), h * edge)
    }
    guard x >= 0, x < w, y >= 0, y < h else { return nil }
    return CGPoint(x: x / w * viewport.width, y: y / h * viewport.height)
  }

  static func framePosition(_ frame: BrowserFrame, bounds: CGRect, point: CGPoint, clamp: Bool = false)
    -> CGPoint?
  {
    framePosition(
      width: frame.width, height: frame.height, viewport: frame.viewport, bounds: bounds, point: point,
      clamp: clamp)
  }

  /// `frameGeometry`: what maps a position to page coordinates (CSS viewport, scale, raster aspect).
  static func geometryKey(_ frame: BrowserFrame) -> String {
    let aspect = (100 * frame.width / frame.height).rounded(.toNearestOrAwayFromZero)
    return "\(frame.viewport.width)|\(frame.viewport.height)|\(Float(frame.viewport.deviceScaleFactor))|\(aspect)"
  }
}
