import Foundation
import Testing

@testable import RefactKit

struct RichMathTests {
  @Test func unicodeRendersSimpleMathFaithfully() {
    #expect(RichTeXUnicode.render("x^2 + y_{ij}") == .init(text: "x² + yᵢⱼ", faithful: true))
    #expect(RichTeXUnicode.render("\\alpha \\le \\beta").text == "α ≤ β")
    #expect(RichTeXUnicode.render("\\mathbb{R}^n").text == "ℝⁿ")
    #expect(RichTeXUnicode.render("90^\\circ").text == "90°")
    #expect(RichTeXUnicode.render("f'(x) = -1").text == "f′(x) = −1")
    #expect(RichTeXUnicode.render("\\text{if } x \\in A").text == "if x ∈ A")
    #expect(RichTeXUnicode.render("\\left( a \\right)").text == "( a )")
    #expect(RichTeXUnicode.render("\\sin x").faithful)
  }

  @Test func unicodeFlagsFormulasThatNeedTypesetting() {
    let frac = RichTeXUnicode.render("\\frac{a+b}{c}")
    #expect(frac.text == "(a+b)/c")
    #expect(!frac.faithful)
    #expect(RichTeXUnicode.render("\\sqrt{x+1}") == .init(text: "√(x+1)", faithful: false))
    #expect(!RichTeXUnicode.render("\\int_0^1 x\\,dx").faithful)
    #expect(!RichTeXUnicode.render("\\sum_{i=1}^n i").faithful)
    #expect(!RichTeXUnicode.render("\\begin{pmatrix}1&0\\\\0&1\\end{pmatrix}").faithful)
    #expect(!RichTeXUnicode.render("e^{i\\pi}").faithful)
    #expect(RichTeXUnicode.render("\\unknowncmd").text == "\\unknowncmd")
  }

  @Test func unicodeIsBoundedOnHostileInput() {
    let deep = String(repeating: "{", count: 1500) + "x" + String(repeating: "}", count: 1500)
    #expect(RichTeXUnicode.render(deep).text.contains("x"))
    let long = String(repeating: "a", count: RichTeXUnicode.maxLength + 1)
    #expect(RichTeXUnicode.render(long) == .init(text: long, faithful: false))
    #expect(RichTeXUnicode.render("\\").text == "\\")
    #expect(RichTeXUnicode.render("x^").text == "x")
  }

  @Test func optionsMatchWebDefaultsAndStayBounded() {
    let options = RichMath.options(display: true)
    #expect(options["trust"] as? Bool == false)
    #expect(options["displayMode"] as? Bool == true)
    #expect(options["output"] as? String == "htmlAndMathml")
    #expect((options["maxExpand"] as? Int ?? .max) <= 1000)
    #expect((options["maxSize"] as? Int ?? .max) <= 50)
    #expect(RichMath.options(display: false)["displayMode"] as? Bool == false)
    #expect(RichMath.cacheKey("x", display: true) != RichMath.cacheKey("x", display: false))
  }

  @Test func outputAllowlistAcceptsKaTeXAndRejectsActiveMarkup() {
    let katex = """
      <span class="katex"><span class="katex-mathml"><math xmlns="http://www.w3.org/1998/Math/MathML"><semantics>\
      <mrow><mi>x</mi></mrow><annotation encoding="application/x-tex">x &lt; one=1</annotation></semantics></math>\
      </span><span class="katex-html" aria-hidden="true"><span class="strut" style="height:0.43em;"></span>\
      <svg xmlns="http://www.w3.org/2000/svg" width="400em" height="1.08em" viewBox="0 0 400000 1080"><path d="M95,702"/></svg></span></span>
      """
    #expect(RichMath.isSafeOutput(katex))
    #expect(!RichMath.isSafeOutput("<span onclick=\"x()\">a</span>"))
    #expect(!RichMath.isSafeOutput("<span/onload=x>a</span>"))
    #expect(!RichMath.isSafeOutput("<script>alert(1)</script>"))
    #expect(!RichMath.isSafeOutput("<a href=\"https://x\">y</a>"))
    #expect(!RichMath.isSafeOutput("<span style=\"background:url(https://x)\"></span>"))
    #expect(!RichMath.isSafeOutput("<img src=x>"))
    #expect(!RichMath.isSafeOutput("<svg><foreignObject></foreignObject></svg>"))
    #expect(!RichMath.isSafeOutput("<span"))
    #expect(!RichMath.isSafeOutput("<!-- x -->"))
    #expect(!RichMath.isSafeOutput(String(repeating: "a", count: RichMath.maxOutputBytes + 1)))
  }

  @Test func displayDocumentIsScriptFreeAndOffline() {
    let html = RichMath.document("<span class=\"katex\">x</span>", style: ".katex{}</style><script>", fontSize: 13)
    #expect(html.contains("script-src 'none'"))
    #expect(html.contains("connect-src 'none'"))
    #expect(!html.contains("<script"))
    #expect(html.range(of: "Content-Security-Policy")!.lowerBound < html.range(of: "class=\"katex\"")!.lowerBound)
    #expect(html.contains("font:13.0px"))
    #expect(RichMath.document("", style: "", fontSize: 500).contains("font:48.0px"))
  }

  static let css = """
    @font-face{font-family:KaTeX_AMS;font-style:normal;font-weight:400;src:url(fonts/KaTeX_AMS-Regular.woff2) format("woff2"),url(fonts/KaTeX_AMS-Regular.woff) format("woff"),url(fonts/KaTeX_AMS-Regular.ttf) format("truetype")}\
    @font-face{font-family:KaTeX_Main;font-style:normal;font-weight:400;src:url(fonts/KaTeX_Main-Regular.woff2) format("woff2"),url(fonts/KaTeX_Main-Regular.woff) format("woff")}\
    @font-face{font-family:KaTeX_Math;font-style:italic;font-weight:400;src:url(fonts/KaTeX_Math-Italic.woff2) format("woff2")}\
    .katex{font:normal 1.21em KaTeX_Main,Times New Roman,serif;line-height:1.2}\
    .katex .mathnormal{font-family:KaTeX_Math;font-style:italic}\
    .katex .amsrm,.katex .mathbb{font-family:KaTeX_AMS}\
    .katex-display{display:block;text-align:center}
    """

  @Test func styleInlinesOnlyUsedWoff2Fonts() {
    let style = RichKaTeXStyle(css: Self.css)
    #expect(style.faces.map(\.file) == ["KaTeX_AMS-Regular.woff2", "KaTeX_Main-Regular.woff2", "KaTeX_Math-Italic.woff2"])
    let html = "<span class=\"katex\"><span class=\"mord mathnormal\">x</span></span>"
    #expect(style.families(usedBy: html) == ["KaTeX_Main", "KaTeX_Math"])
    #expect(style.families(usedBy: html + "<span class=\"mord amsrm\">ℝ</span>").contains("KaTeX_AMS"))
    var requested: [String] = []
    let sheet = style.stylesheet(for: html) { file in
      requested.append(file)
      return "QUJD"
    }
    #expect(requested == ["KaTeX_Main-Regular.woff2", "KaTeX_Math-Italic.woff2"])
    #expect(sheet.contains("src:url(data:font/woff2;base64,QUJD) format(\"woff2\")"))
    #expect(!sheet.contains("fonts/"))
    #expect(!sheet.contains(".woff)"))
    #expect(sheet.contains(".katex-display{display:block;text-align:center}"))
    #expect(sheet.contains("font-family:KaTeX_Math;font-style:italic;font-weight:400"))
  }

  @Test func paragraphHTMLEscapesProseAndKeepsCheckedLinks() {
    let content: [RichInline] = [
      .text("If <b>&\" "), .math("\\frac{a}{b}"), .text(" then "), .strong([.text("ok")]), .lineBreak,
      .link(.external(URL(string: "https://example.com/?a=1&b=\"2\"")!), [.text("site")]),
      .link(nil, [.text("blocked")]), .code("<x>"), .math("x^2"),
    ]
    #expect(RichMathHTML.needsTypesetting(content))
    #expect(!RichMathHTML.needsTypesetting([.text("a "), .math("x^2"), .math("\\alpha")]))
    #expect(RichMathHTML.mathSources(content) == ["\\frac{a}{b}", "x^2"])
    let katex = "<span class=\"katex\">F</span>"
    let html = RichMathHTML.paragraph(content, math: ["\\frac{a}{b}": katex], links: true)
    #expect(html.hasPrefix("<p>If &lt;b&gt;&amp;&quot; <span class=\"katex\">F</span> then <strong>ok</strong><br>"))
    #expect(html.contains("<a href=\"https://example.com/?a=1&amp;b=%222%22\">site</a>"))
    #expect(html.contains("blocked<code>&lt;x&gt;</code>"))
    #expect(html.contains("<span class=\"katex-source\">x²</span>"))
    let inert = RichMathHTML.paragraph(content, math: ["\\frac{a}{b}": "<script>x</script>"], links: false)
    #expect(!inert.contains("<a "))
    #expect(!inert.contains("<script"))
    #expect(inert.contains("(a)/(b)") || inert.contains("a/b"))
    #expect(RichMathHTML.plainText(content).contains("\\frac{a}{b}"))
  }

  @Test func inlineMathInAttributedTextIsReadableUnicode() {
    let text = RichAttributed.make([.text("Area "), .math("\\pi r^2")])
    #expect(String(text.characters) == "Area π r²")
  }
}
