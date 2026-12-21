import Foundation
import SwiftUI
import Testing

@testable import RefactKit

private func json(_ text: String) -> JSON { JSON.appsParse(text)! }

@Suite struct AppIconTests {
  @Test func artworkValidationMirrorsTheWebGuard() throws {
    let artwork = try #require(
      AppIconArtwork.parse(
        json(
          ##"{"view_box":[0,0,24,24],"nodes":[{"tag":"g","attrs":{"fill":"none","stroke":"currentColor","stroke-width":"2","stroke-linecap":"round"},"children":[{"tag":"path","attrs":{"d":"M2 3L12 20 22 3Z"},"children":[]},{"tag":"circle","attrs":{"cx":"12","cy":"9","r":"2","fill":"#aabbcc"},"children":[]}]}]}"##
        )))
    #expect(artwork.nodes[0].children.count == 2)
    let rejected = [
      #"{"view_box":[0,0,0,24],"nodes":[]}"#,
      #"{"view_box":[0,0,24],"nodes":[]}"#,
      #"{"view_box":[0,0,9999,24],"nodes":[]}"#,
      #"{"view_box":[0,0,24,24],"nodes":[{"tag":"image","attrs":{},"children":[]}]}"#,
      #"{"view_box":[0,0,24,24],"nodes":[{"tag":"path","attrs":{"fill":"url(#x)"},"children":[]}]}"#,
      #"{"view_box":[0,0,24,24],"nodes":[{"tag":"path","attrs":{"onclick":"x"},"children":[]}]}"#,
      #"{"view_box":[0,0,24,24],"nodes":[{"tag":"path","attrs":{"d":"L1 1"},"children":[]}]}"#,
      #"{"view_box":[0,0,24,24],"nodes":[{"tag":"rect","attrs":{"d":"M1 1"},"children":[]}]}"#,
      #"{"view_box":[0,0,24,24],"nodes":[{"tag":"rect","attrs":{"width":"5000"},"children":[]}]}"#,
      #"{"view_box":[0,0,24,24],"nodes":[{"tag":"path","attrs":{},"children":[{"tag":"path","attrs":{},"children":[]}]}]}"#,
    ]
    for fixture in rejected { #expect(AppIconArtwork.parse(json(fixture)) == nil, "\(fixture)") }
    let many = (0..<65).map { _ in #"{"tag":"circle","attrs":{"r":"1"},"children":[]}"# }.joined(separator: ",")
    #expect(AppIconArtwork.parse(json(#"{"view_box":[0,0,24,24],"nodes":[\#(many)]}"#)) == nil)
  }

  @Test func paintParsing() {
    #expect(AppIconPaint.parse("none") == AppIconPaint.none)
    #expect(AppIconPaint.parse("currentColor") == .current)
    #expect(AppIconPaint.parse("#fff") == .rgba(1, 1, 1, 1))
    #expect(AppIconPaint.parse("#00000080") == .rgba(0, 0, 0, 128.0 / 255))
    #expect(AppIconPaint.parse("#ggg") == nil)
    #expect(AppIconPaint.parse("red") == nil)
  }

  @Test func pathParserHandlesCompactSyntaxAndArcs() throws {
    let path = try #require(AppSVGPath.path("M2 3L12 20 22 3Z"))
    #expect(path.boundingRect.minX == 2)
    #expect(path.boundingRect.maxX == 22)
    #expect(path.boundingRect.maxY == 20)
    let relative = try #require(AppSVGPath.path("m1-1h10v10H1z"))
    #expect(relative.boundingRect == CGRect(x: 1, y: -1, width: 10, height: 10))
    // Arc flags without separators ("01") and implicit repeated commands.
    let arc = try #require(AppSVGPath.path("M0 10a10 10 0 01 20 0"))
    #expect(abs(arc.boundingRect.minY - 0) < 0.01)
    #expect(abs(arc.boundingRect.maxX - 20) < 0.01)
    #expect(AppSVGPath.path("M1 1 C 2 2") == nil)
    #expect(AppSVGPath.path("M1 1 X 2 2") == nil)
    #expect(AppSVGPath.path("M0 0Q5 5 10 0T20 0S25 5 30 0") != nil)
    #expect(AppSVGPath.points("1,2 3,4") == [CGPoint(x: 1, y: 2), CGPoint(x: 3, y: 4)])
    #expect(AppSVGPath.points("1,2 3") == nil)
  }

  @Test func geometryForShapes() throws {
    let rect = try #require(
      AppIconRenderer.geometry(AppIconNode(tag: "rect", attrs: ["x": "1", "y": "2", "width": "3", "height": "4", "rx": "9"], children: [])))
    #expect(rect.boundingRect == CGRect(x: 1, y: 2, width: 3, height: 4))
    let circle = try #require(AppIconRenderer.geometry(AppIconNode(tag: "circle", attrs: ["cx": "5", "cy": "5", "r": "2"], children: [])))
    #expect(circle.boundingRect == CGRect(x: 3, y: 3, width: 4, height: 4))
    #expect(AppIconRenderer.geometry(AppIconNode(tag: "ellipse", attrs: ["rx": "0", "ry": "1"], children: [])) == nil)
  }

  @Test func lucideIconsMapToSymbols() {
    #expect(AppIconSymbols.symbol(for: "lucide:globe") == "globe")
    #expect(AppIconSymbols.symbol(for: "lucide:unknown") == AppIconSymbols.fallback)
    #expect(AppIconSymbols.symbol(for: "ui/icon.svg") == AppIconSymbols.fallback)
    #expect(AppIconSymbols.symbol(for: nil) == AppIconSymbols.fallback)
  }
}
