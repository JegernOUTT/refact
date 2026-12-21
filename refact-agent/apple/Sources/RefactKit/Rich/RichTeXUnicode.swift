import Foundation

/// Native Unicode rendering of simple TeX (`x^2`, `\alpha \le \beta`,
/// `\mathbb{R}^n`). `faithful` is false when the result only approximates the
/// typeset formula (fractions, roots, matrices, big operators with limits,
/// unknown commands); such paragraphs are typeset with KaTeX instead.
enum RichTeXUnicode {
  struct Result: Equatable {
    var text: String
    var faithful: Bool
  }

  static let maxLength = 2_000

  static func render(_ tex: String) -> Result {
    guard tex.count <= maxLength else { return Result(text: tex, faithful: false) }
    var parser = Parser(chars: Array(tex))
    let raw = parser.sequence(depth: 0, closer: nil)
    var out = ""
    var lastSpace = true
    for ch in raw {
      if ch == " " {
        if !lastSpace { out.append(ch) }
        lastSpace = true
      } else {
        out.append(ch)
        lastSpace = false
      }
    }
    while out.last == " " { out.removeLast() }
    return Result(text: out, faithful: parser.faithful)
  }

  static func text(_ tex: String) -> String { render(tex).text }

  private struct Parser {
    let chars: [Character]
    var i = 0
    var faithful = true

    mutating func sequence(depth: Int, closer: Character?) -> String {
      var out = ""
      while i < chars.count {
        let ch = chars[i]
        if let closer, ch == closer {
          i += 1
          return out
        }
        if ch == "^" || ch == "_" {
          i += 1
          if bigOperator(out) { faithful = false }
          out += script(argument(depth: depth), sup: ch == "^")
        } else {
          out += atom(depth: depth)
        }
      }
      return out
    }

    private func bigOperator(_ s: String) -> Bool {
      guard let last = s.last else { return false }
      return "∑∏∫∬∮⋃⋂".contains(last) || s.hasSuffix("lim")
    }

    mutating func argument(depth: Int) -> String {
      while i < chars.count, chars[i] == " " { i += 1 }
      guard i < chars.count else { return "" }
      return atom(depth: depth)
    }

    mutating func atom(depth: Int) -> String {
      let ch = chars[i]
      if ch == "{" {
        i += 1
        if depth > 24 {
          faithful = false
          return raw(closer: "}")
        }
        return sequence(depth: depth + 1, closer: "}")
      }
      if ch == "\\" { return command(depth: depth) }
      i += 1
      switch ch {
      case "-": return "−"
      case "*": return "∗"
      case "'": return "′"
      case "~": return " "
      case "}": return ""
      case "&":
        faithful = false
        return " "
      default: return String(ch)
      }
    }

    mutating func raw(closer: Character) -> String {
      var level = 0
      var out = ""
      while i < chars.count {
        let ch = chars[i]
        i += 1
        if ch == "{" { level += 1 }
        if ch == closer {
          if level == 0 { return out }
          level -= 1
        }
        out.append(ch)
      }
      return out
    }

    mutating func command(depth: Int) -> String {
      i += 1
      guard i < chars.count else { return "\\" }
      let first = chars[i]
      if !(first.isASCII && first.isLetter) {
        i += 1
        switch first {
        case ",", ":", ">": return "\u{2009}"
        case ";", " ": return " "
        case "!": return ""
        case "\\":
          faithful = false
          return "; "
        default: return String(first)
        }
      }
      var name = ""
      while i < chars.count, chars[i].isASCII, chars[i].isLetter {
        name.append(chars[i])
        i += 1
      }
      if let symbol = RichTeXUnicode.symbols[name] { return symbol }
      if RichTeXUnicode.functions.contains(name) { return name }
      let next = depth + 1
      switch name {
      case "frac", "dfrac", "tfrac", "cfrac":
        faithful = false
        let a = argument(depth: next)
        let b = argument(depth: next)
        return wrap(a) + "/" + wrap(b)
      case "binom", "dbinom", "tbinom":
        faithful = false
        let a = argument(depth: next)
        let b = argument(depth: next)
        return "C(\(a), \(b))"
      case "sqrt":
        faithful = false
        var index = ""
        if i < chars.count, chars[i] == "[" {
          i += 1
          index = RichTeXUnicode.mapped(raw(closer: "]"), sup: true) ?? ""
        }
        return index + "√" + wrap(argument(depth: next))
      case "mathbb", "Bbb":
        return argument(depth: next).map { RichTeXUnicode.doubleStruck($0) }.joined()
      case "text", "textrm", "textnormal", "mbox", "hbox", "textit", "textbf", "texttt", "textsf", "emph":
        while i < chars.count, chars[i] == " " { i += 1 }
        if i < chars.count, chars[i] == "{" {
          i += 1
          return raw(closer: "}")
        }
        return argument(depth: next)
      case "mathrm", "operatorname", "mathbf", "boldsymbol", "bm", "mathit", "mathsf", "mathtt", "mathnormal":
        return argument(depth: next)
      case "mathcal", "mathscr", "mathfrak":
        faithful = false
        return argument(depth: next)
      case "left", "right", "bigl", "bigr", "big", "Big", "bigg", "Bigg", "Bigl", "Bigr", "biggl", "biggr", "middle":
        while i < chars.count, chars[i] == " " { i += 1 }
        if i < chars.count, chars[i] == "." {
          i += 1
          return ""
        }
        return ""
      case "displaystyle", "textstyle", "scriptstyle", "limits", "nolimits", "nonumber", "notag":
        return ""
      case "begin", "end":
        faithful = false
        let env = argument(depth: next)
        if name == "begin", i < chars.count, chars[i] == "{", env == "array" { _ = argument(depth: next) }
        switch env {
        case "pmatrix": return name == "begin" ? "(" : ")"
        case "bmatrix": return name == "begin" ? "[" : "]"
        case "vmatrix": return "|"
        case "Bmatrix": return name == "begin" ? "{" : "}"
        default: return ""
        }
      case "overline", "underline":
        let mark: Character = name == "overline" ? "\u{0305}" : "\u{0332}"
        return argument(depth: next).map { String($0) + String(mark) }.joined()
      case "bar", "hat", "widehat", "tilde", "widetilde", "vec", "dot", "ddot":
        let marks: [String: String] = [
          "bar": "\u{0304}", "hat": "\u{0302}", "widehat": "\u{0302}", "tilde": "\u{0303}",
          "widetilde": "\u{0303}", "vec": "\u{20D7}", "dot": "\u{0307}", "ddot": "\u{0308}",
        ]
        let arg = argument(depth: next)
        if arg.count != 1 { faithful = false }
        return arg + (marks[name] ?? "")
      case "not":
        return argument(depth: next) + "\u{0338}"
      case "quad": return "\u{2003}"
      case "qquad": return "\u{2003}\u{2003}"
      default:
        faithful = false
        return "\\" + name
      }
    }

    mutating func script(_ s: String, sup: Bool) -> String {
      if s.isEmpty { return "" }
      if s.allSatisfy({ $0 == "′" }) { return s }
      if sup, s == "∘" { return "°" }
      if let mapped = RichTeXUnicode.mapped(s, sup: sup) { return mapped }
      faithful = false
      return (sup ? "^" : "_") + wrap(s)
    }

    func wrap(_ s: String) -> String {
      if s.count <= 1 || s.allSatisfy({ $0.isLetter || $0.isNumber }) { return s }
      return "(" + s + ")"
    }
  }

  static func mapped(_ s: String, sup: Bool) -> String? {
    let table = sup ? superscripts : subscripts
    var out = ""
    for ch in s {
      guard let m = table[ch] else { return nil }
      out.append(m)
    }
    return out
  }

  static func doubleStruck(_ ch: Character) -> String {
    let special: [Character: String] = ["C": "ℂ", "H": "ℍ", "N": "ℕ", "P": "ℙ", "Q": "ℚ", "R": "ℝ", "Z": "ℤ"]
    if let s = special[ch] { return s }
    guard let v = ch.unicodeScalars.first?.value, ch.unicodeScalars.count == 1 else { return String(ch) }
    let base: UInt32
    switch v {
    case 0x41...0x5A: base = 0x1D538 + (v - 0x41)
    case 0x61...0x7A: base = 0x1D552 + (v - 0x61)
    case 0x30...0x39: base = 0x1D7D8 + (v - 0x30)
    default: return String(ch)
    }
    return Unicode.Scalar(base).map { String(Character($0)) } ?? String(ch)
  }

  static let superscripts: [Character: Character] = [
    "0": "⁰", "1": "¹", "2": "²", "3": "³", "4": "⁴", "5": "⁵", "6": "⁶", "7": "⁷", "8": "⁸", "9": "⁹",
    "+": "⁺", "−": "⁻", "=": "⁼", "(": "⁽", ")": "⁾", "a": "ᵃ", "b": "ᵇ", "c": "ᶜ", "d": "ᵈ", "e": "ᵉ",
    "f": "ᶠ", "g": "ᵍ", "h": "ʰ", "i": "ⁱ", "j": "ʲ", "k": "ᵏ", "l": "ˡ", "m": "ᵐ", "n": "ⁿ", "o": "ᵒ",
    "p": "ᵖ", "r": "ʳ", "s": "ˢ", "t": "ᵗ", "u": "ᵘ", "v": "ᵛ", "w": "ʷ", "x": "ˣ", "y": "ʸ", "z": "ᶻ",
    "T": "ᵀ", "∗": "*",
  ]

  static let subscripts: [Character: Character] = [
    "0": "₀", "1": "₁", "2": "₂", "3": "₃", "4": "₄", "5": "₅", "6": "₆", "7": "₇", "8": "₈", "9": "₉",
    "+": "₊", "−": "₋", "=": "₌", "(": "₍", ")": "₎", "a": "ₐ", "e": "ₑ", "h": "ₕ", "i": "ᵢ", "j": "ⱼ",
    "k": "ₖ", "l": "ₗ", "m": "ₘ", "n": "ₙ", "o": "ₒ", "p": "ₚ", "r": "ᵣ", "s": "ₛ", "t": "ₜ", "u": "ᵤ",
    "v": "ᵥ", "x": "ₓ",
  ]

  static let functions: Set<String> = [
    "sin", "cos", "tan", "cot", "sec", "csc", "arcsin", "arccos", "arctan", "sinh", "cosh", "tanh", "log", "ln",
    "lg", "exp", "lim", "max", "min", "sup", "inf", "det", "gcd", "deg", "dim", "ker", "arg", "Pr", "mod", "bmod",
  ]

  static let symbols: [String: String] = [
    "alpha": "α", "beta": "β", "gamma": "γ", "delta": "δ", "epsilon": "ϵ", "varepsilon": "ε", "zeta": "ζ",
    "eta": "η", "theta": "θ", "vartheta": "ϑ", "iota": "ι", "kappa": "κ", "lambda": "λ", "mu": "μ", "nu": "ν",
    "xi": "ξ", "pi": "π", "varpi": "ϖ", "rho": "ρ", "varrho": "ϱ", "sigma": "σ", "varsigma": "ς", "tau": "τ",
    "upsilon": "υ", "phi": "ϕ", "varphi": "φ", "chi": "χ", "psi": "ψ", "omega": "ω", "Gamma": "Γ",
    "Delta": "Δ", "Theta": "Θ", "Lambda": "Λ", "Xi": "Ξ", "Pi": "Π", "Sigma": "Σ", "Upsilon": "Υ",
    "Phi": "Φ", "Psi": "Ψ", "Omega": "Ω", "times": "×", "cdot": "⋅", "pm": "±", "mp": "∓", "div": "÷",
    "le": "≤", "leq": "≤", "ge": "≥", "geq": "≥", "ne": "≠", "neq": "≠", "approx": "≈", "equiv": "≡",
    "sim": "∼", "simeq": "≃", "cong": "≅", "propto": "∝", "infty": "∞", "partial": "∂", "nabla": "∇",
    "sum": "∑", "prod": "∏", "int": "∫", "iint": "∬", "oint": "∮", "bigcup": "⋃", "bigcap": "⋂",
    "in": "∈", "notin": "∉", "ni": "∋", "subset": "⊂", "subseteq": "⊆", "supset": "⊃", "supseteq": "⊇",
    "cup": "∪", "cap": "∩", "emptyset": "∅", "varnothing": "∅", "forall": "∀", "exists": "∃", "neg": "¬",
    "lnot": "¬", "land": "∧", "wedge": "∧", "lor": "∨", "vee": "∨", "to": "→", "rightarrow": "→",
    "leftarrow": "←", "gets": "←", "Rightarrow": "⇒", "Leftarrow": "⇐", "iff": "⟺", "implies": "⟹",
    "leftrightarrow": "↔", "Leftrightarrow": "⇔", "mapsto": "↦", "uparrow": "↑", "downarrow": "↓",
    "ldots": "…", "cdots": "⋯", "dots": "…", "vdots": "⋮", "ddots": "⋱", "circ": "∘", "bullet": "•",
    "star": "⋆", "ast": "∗", "oplus": "⊕", "otimes": "⊗", "perp": "⊥", "parallel": "∥", "angle": "∠",
    "degree": "°", "prime": "′", "hbar": "ℏ", "ell": "ℓ", "Re": "ℜ", "Im": "ℑ", "aleph": "ℵ",
    "langle": "⟨", "rangle": "⟩", "lceil": "⌈", "rceil": "⌉", "lfloor": "⌊", "rfloor": "⌋", "mid": "∣",
    "vert": "|", "lvert": "|", "rvert": "|", "Vert": "‖", "lVert": "‖", "rVert": "‖", "ll": "≪", "gg": "≫",
    "setminus": "∖", "therefore": "∴", "because": "∵", "top": "⊤", "bot": "⊥", "lbrace": "{", "rbrace": "}",
    "colon": ":", "cdotp": "⋅", "dagger": "†", "checkmark": "✓",
  ]
}
