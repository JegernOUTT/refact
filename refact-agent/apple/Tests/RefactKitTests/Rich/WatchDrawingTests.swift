import Foundation
import Testing
@testable import RefactKit

@MainActor @Suite struct WatchDrawingTests {
  @Test func drawsPathsAndPreservesLabels() throws {
    let drawing = try #require(WatchDrawing("""
      <svg viewBox="-10 2 180 60" fill="currentColor">
        <rect x="2" y="6" width="24" height="16" fill="#adc"/>
        <text x="0" y="18">A &amp; B</text>
        <path d="M26 14h12M82 14l10 0" stroke="#ffb457"/>
        <circle cx="40" cy="14" r="2"/>
      </svg>
      """))
    #expect(drawing.box == CGRect(x: -10, y: 2, width: 180, height: 60))
    #expect(drawing.marks.count == 4)
    #expect(drawing.labels == ["A & B"])
    guard case .shape(let path, _, _, _) = drawing.marks[2] else { Issue.record("Expected connector"); return }
    #expect(path.currentPoint == CGPoint(x: 92, y: 14))
  }

  @Test func neverDrawsPartialOrUnboundedScenes() {
    let shapes = ["<path d='M0 0Q3 9 2 1'/>", "<g transform='scale(2)'/>", "<circle r='NaN'/>",
      "<image href='https://example.invalid/a'/>", "<text x='0'><tspan>nested</tspan></text>",
      "<rect width='1e999' height='5'/>", String(repeating: "<line/>", count: 260)]
    for shape in shapes {
      #expect(WatchDrawing("<svg viewBox='0 0 40 40'><circle r='5'/>\(shape)</svg>") == nil)
    }
    #expect(WatchDrawing("<svg viewBox='0 0 0 40'><circle r='2'/></svg>") == nil)
    #expect(WatchDrawing("<svg viewBox='0 0 8 8'><text>" + String(repeating: "x", count: 70000) + "</text></svg>") == nil)
    #expect(RichFence.kind(language: "svg", closed: false) == .code)
  }

  @Test func thumbnailUsesOnlyRealRasterBytes() throws {
    let data = try #require(Data(base64Encoded: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="))
    #expect(WatchMedia.thumbnail(data)?.width == 1)
    #expect(WatchMedia.thumbnail(Data("<svg/>".utf8)) == nil)
    #expect(WatchMedia.thumbnail(Data(repeating: 0, count: 2_000_001)) == nil)
  }

  @Test func diagramRetainsMessageDirectionAndEdgeLabels() throws {
    let sequence = try #require(WatchDiagram(code: "sequenceDiagram\nparticipant A as App\nA->>Engine: GET v1/event-bus\nEngine-->>A: hello"))
    #expect(sequence.summary == "Participants: App, Engine. App to Engine: GET v1/event-bus. Engine to App (dotted): hello")
    let flow = try #require(WatchDiagram(code: "flowchart LR\nB(Build) -->|ok| C([Ship])\nA[Start] --> B"))
    #expect(flow.summary == "3 steps: Start, then Build, then Ship (ok)")
    for graph in ["A-->B\nA-->C", "A-->B-->A", "A-->B\nC-->D", "A-->B\nclick B \"link\"", "A-->B\n%%{directive}%%"] {
      #expect(WatchDiagram(code: "graph TD\n" + graph) == nil)
    }
    #expect(WatchDiagram(code: "sequenceDiagram\nA->>+B: login") == nil)
  }
}
