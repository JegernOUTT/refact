import Testing
@testable import RefactKit

@MainActor @Suite struct WatchHTMLNativeTests {
  @Test func nativeTrailReader() {
    let page = WatchHTMLDocument("""
      <h2>Trail plan</h2>
      <progress aria-label="Route" value="3" max="4"></progress>
      <label><input type="checkbox">Pack water</label>
      <label>Distance<input type="range" min="1" max="10" value="4"></label>
      <details><summary>Notes</summary><p>Leave before noon.</p></details>
      """)
    #expect(!page.isEmpty)
    #expect(!page.hasScripts)
    #expect(page.summary == "Trail plan Route Pack water Distance Notes")
    #expect(page.rows.map(\.label) == ["Trail plan", "Route", "Pack water", "Distance", "Notes", "Leave before noon."])
    #expect(page.rows.map(\.content) == [
      .heading, .progress(0.75), .checkbox(false), .range(4, 1...10, step: 1), .details(open: false), .text,
    ])
    #expect(page.rows.last?.parents == [4])
  }

  @Test func nestedOpenDetailsAndAssociatedLabels() {
    let page = WatchHTMLDocument("""
      <details open><summary>Trip &amp; <strong>gear</strong></summary>
      <details><summary>Extras</summary><input checked disabled id='a' TYPE=CHECKBOX>
      <label for='a'>Hat &#x26; gloves</label></details><p>Forecast</p></details>
      <label for=b>Days</label><input id=b type=range min=-2 max=8 value=20 step=2>
      """)
    #expect(page.rows.map(\.label) == ["Trip & gear", "Extras", "Hat & gloves", "Forecast", "Days"])
    #expect(page.rows.map(\.parents) == [[], [0], [0, 1], [0], []])
    #expect(page.rows.map(\.disabled) == [false, false, true, false, false])
    #expect(page.rows.map(\.content) == [
      .details(open: true), .details(open: false), .checkbox(true), .text, .range(8, -2...8, step: 2),
    ])
  }

  @Test func treatsScriptsStylesAndCommentsAsOpaque() {
    let page = WatchHTMLDocument("""
      <!DOCTYPE html><head><title>Not body text</title>
      <script src='https://example.invalid/a'></script></head>
      <body><h1>Actual</h1><!-- <input type=checkbox> -->
      <ScRiPt data-attr='>'>if (a < b) s = '</scriptx><input type=range>'</sCrIpT >
      <STYLE>p::before { content: '</style-no><details open>hidden' }</STYLE>
      <p title='> <input type=range>'>5 < 6 &lt;input&gt;</p>
      <script>unterminated <input type=checkbox>
      """)
    #expect(page.hasScripts)
    #expect(page.rows.map(\.label) == ["Actual", "5 < 6 <input>"])
    #expect(page.rows.map(\.content) == [.heading, .text])
    #expect(WatchHTMLDocument("<style>\u{301}<input type=checkbox>").isEmpty)
    #expect(WatchHTMLDocument("<script/><input type=range>").isEmpty)
    #expect(WatchHTMLDocument("<script><!--<script></script><input type=range>--></script>").isEmpty)
    #expect(WatchHTMLDocument("<script data-a='unterminated><input type=range>").isEmpty)
    #expect(!WatchHTMLDocument("<!-- <script> -->").hasScripts)
  }

  @Test func noNavigationSubmissionOrExternalMedia() {
    let page = WatchHTMLDocument("""
      <form action='https://example.invalid'><input type=password value=secret>
      <button>Send</button><input type=submit><input type=checkbox hidden></form>
      <iframe src='https://example.invalid'><input type=range></iframe>
      <img src='https://example.invalid/photo'><a onclick='go()' href='https://example.invalid'>Read</a>
      <template><input type=range></template><textarea>secret</textarea>
      """)
    #expect(page.hasScripts)
    #expect(page.rows.map(\.content) == [.text])
    #expect(page.summary == "Read")
  }

  @Test func boundsNumericInputsBeforeCreatingControls() {
    let page = WatchHTMLDocument("""
      <progress value=99 max=2>fallback</progress><progress value=-1></progress><progress></progress>
      <input type=range min=1 max=1><input type=range step=0><input type=range step=1e-99>
      <input type=range min=-1 max=1 step=0.5 value=0.7>
      <input type=range step=any value=NaN max=inf>
      <progress value=0.5/><input type=checkbox/>
      """)
    #expect(page.rows.map(\.content) == [
      .progress(1), .progress(0), .progress(nil), .range(0.5, -1...1, step: 0.5),
      .range(50, 0...100, step: nil), .progress(0.5), .checkbox(false),
    ])
  }

  @Test func inlineDrawingOnlyUsesLocalVectorPath() {
    let vector = "<svg viewBox='0 0 20 20' aria-label='Dot'><title>Dot</title><circle cx='10' cy='10' r='8'/></svg>"
    let page = WatchHTMLDocument(vector + "<p>Caption</p>")
    #expect(page.rows.map(\.content) == [.svg(vector), .text])
    #expect(page.summary == "Dot Caption")
    #expect(WatchDrawing(vector) != nil)
    let scripted = WatchHTMLDocument("<svg><script>'</svg><input type=range>'</script></svg>")
    #expect(scripted.hasScripts)
    #expect(scripted.isEmpty)
  }

  @Test func rejectsOversizeAndExcessRowsRatherThanRenderingPartialPages() {
    #expect(WatchHTMLDocument(String(repeating: "é", count: 32_769)).isEmpty)
    #expect(WatchHTMLDocument(String(repeating: "<p>x</p>", count: 97)).isEmpty)
    #expect(WatchHTMLDocument(String(repeating: "<span>", count: 1025) + "x").isEmpty)
    #expect(WatchHTMLDocument(String(repeating: "x", count: 200)).summary.count == 160)
  }
}
