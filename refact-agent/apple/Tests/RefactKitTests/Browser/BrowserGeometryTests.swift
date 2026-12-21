import CoreGraphics
import Foundation
import Testing

@testable import RefactKit

@Suite("Browser geometry and addresses")
struct BrowserGeometryTests {
  @Test func clampsPaneLikeWeb() {
    #expect(BrowserGeometry.clampPaneSize(width: 50, height: 5000) == (120, 720))
    #expect(BrowserGeometry.clampPaneSize(width: 1000.4, height: 700.6) == (1000, 701))
    #expect(BrowserGeometry.clampPaneSize(width: 2000, height: 200) == (1200, 200))
    #expect(BrowserGeometry.clampPaneSize(width: 900, height: 900, bounds: CGSize(width: 500, height: 0)) == (500, 900))
    #expect(BrowserGeometry.paneScale(3) == 2 && BrowserGeometry.paneScale(0.5) == 1)
  }

  @Test func mapsPointsThroughLetterbox() throws {
    // A 400x300 CSS viewport rendered at 2x into an 800x600 raster, shown in a 1000x500 canvas:
    // the frame is 666.67x500, centered with 166.67 pt bars left and right.
    let viewport = BrowserFrameViewport(width: 400, height: 300, deviceScaleFactor: 2)
    let bounds = CGRect(x: 0, y: 0, width: 1000, height: 500)
    let center = try #require(
      BrowserGeometry.framePosition(width: 800, height: 600, viewport: viewport, bounds: bounds, point: CGPoint(x: 500, y: 250)))
    #expect(abs(center.x - 200) < 1e-9 && abs(center.y - 150) < 1e-9)
    #expect(
      BrowserGeometry.framePosition(width: 800, height: 600, viewport: viewport, bounds: bounds, point: CGPoint(x: 100, y: 250))
        == nil)
    let clamped = try #require(
      BrowserGeometry.framePosition(
        width: 800, height: 600, viewport: viewport, bounds: bounds, point: CGPoint(x: 10, y: 900), clamp: true))
    #expect(clamped.x == 0 && clamped.y < 300 && clamped.y > 299.99)
    let fitted = BrowserGeometry.fittedRect(width: 800, height: 600, in: bounds)
    #expect(abs(fitted.minX - 166.666) < 0.01 && fitted.height == 500)
  }

  @Test func zoomMathMatchesEngineLimits() {
    let pane = BrowserFrameViewport(width: 1000, height: 700, deviceScaleFactor: 2)
    #expect(BrowserGeometry.paneDeviceMetrics(pane, zoom: 1.25) == BrowserFrameViewport(width: 800, height: 560, deviceScaleFactor: 2.5))
    #expect(BrowserGeometry.stepZoom(1, .zoomIn) == 1.1 && BrowserGeometry.stepZoom(1, .zoomOut) == 0.9)
    #expect(BrowserGeometry.stepZoom(5, .zoomIn) == 5 && BrowserGeometry.stepZoom(0.25, .zoomOut) == 0.25)
    #expect(BrowserGeometry.clampPaneZoom(pane, requested: 1.5) == 1.5)
    // 200 CSS px tall at zoom 2 would be 100 px, below the 120 px minimum side: step back toward 100%.
    let small = BrowserFrameViewport(width: 400, height: 200, deviceScaleFactor: 1)
    #expect(BrowserGeometry.clampPaneZoom(small, requested: 2) == 1.5)
    #expect(BrowserGeometry.clampPaneZoom(small, requested: .nan) == 1)
  }

  @Test func comparesScaleAsFloat32() {
    let a = BrowserFrameViewport(width: 10, height: 10, deviceScaleFactor: 1.1)
    let b = BrowserFrameViewport(width: 10, height: 10, deviceScaleFactor: 1.1000000001)
    #expect(BrowserGeometry.samePaneSize(a, b))
    #expect(!BrowserGeometry.samePaneSize(a, BrowserFrameViewport(width: 11, height: 10, deviceScaleFactor: 1.1)))
  }

  @Test(arguments: [
    (" example.test/a?q=1#top ", "https://example.test/a?q=1#top"),
    ("example.test:8080", "https://example.test:8080/"),
    ("8.8.8.8", "https://8.8.8.8/"),
    ("localhost:8123/path", "http://localhost:8123/path"),
    ("127.0.0.1:8000", "http://127.0.0.1:8000/"),
    ("[::1]:8000/a", "http://[::1]:8000/a"),
    ("192.168.1.2", "http://192.168.1.2/"),
    ("https://localhost", "https://localhost/"),
    ("https://münchen.example/", "https://xn--mnchen-3ya.example/"),
    ("münchen.example/a", "https://xn--mnchen-3ya.example/a"),
    ("view-source:https://example.test", "view-source:https://example.test/"),
    ("http://example.test", "http://example.test/"),
    ("HTTPS://Example.TEST:443/x", "https://example.test/x"),
    ("about:blank", "about:blank"),
  ])
  func normalizesAddress(_ draft: String, _ expected: String) {
    #expect(BrowserAddress.normalize(draft) == expected)
  }

  @Test(arguments: [
    "", "foo", "//example.test", "/example.test", "../a.test", "./a.test", "path/to/page",
    "user@example.test", "https://user:pwd@example.test", "http://@example.test", "ftp://example.test",
    "mailto:me@example.test", "about:config", "javascript:123", "https:/example.test",
    "https:///example.test", "data:text/plain,foo", "exa mple.test", "example.test:99999", "example.test:no",
    "example..test", "-bad.test", "127.1", "0x7f000001", "foo\\bar.test", "file:///etc/hosts",
    "view-source:javascript:1", "http://127.1/",
  ])
  func keepsAddressOutOfNavigation(_ draft: String) {
    #expect(BrowserAddress.normalize(draft) == nil)
  }
}
