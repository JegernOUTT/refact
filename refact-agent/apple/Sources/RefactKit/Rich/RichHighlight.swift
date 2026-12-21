import Foundation

/// Token classes produced by `RichHighlighter`.
enum RichToken: Hashable, Sendable {
  case keyword, string, comment, number, literal, type, tag, attribute, meta, inserted, deleted
}

/// A small deterministic syntax highlighter for fenced code (the web uses
/// Shiki). It recognises comments, strings, numbers, keywords, literals,
/// types, markup tags/attributes and diff lines for common languages; other
/// languages render as plain monospaced text.
enum RichHighlighter {
  struct Segment: Hashable, Sendable {
    var text: String
    var token: RichToken?
  }

  /// Highlighting is skipped above this size, like `MAX_HIGHLIGHT_CHARS`.
  static let maxCharacters = 50_000

  static func excerpt(_ code: String, lines: Int?) -> String {
    guard let lines else { return code }
    guard lines > 0 else { return "" }
    var remaining = lines
    for index in code.indices where code[index].isNewline {
      remaining -= 1
      if remaining == 0 { return String(code[..<index]) }
    }
    return code
  }

  static func segments(_ code: String, language: String) -> [Segment] {
    guard code.utf16.count <= maxCharacters, let spec = Spec.forLanguage(language) else {
      return [Segment(text: code, token: nil)]
    }
    var scanner = Scanner(chars: Array(code), spec: spec)
    return scanner.run()
  }

  /// Human label for a fence language (`ts` → `TypeScript`).
  static func displayName(_ language: String) -> String {
    let names: [String: String] = [
      "": "Text", "text": "Text", "txt": "Text", "plaintext": "Text", "js": "JavaScript",
      "javascript": "JavaScript", "jsx": "JSX", "ts": "TypeScript", "typescript": "TypeScript",
      "tsx": "TSX", "py": "Python", "python": "Python", "rb": "Ruby", "ruby": "Ruby", "rs": "Rust",
      "rust": "Rust", "go": "Go", "golang": "Go", "swift": "Swift", "kt": "Kotlin",
      "kotlin": "Kotlin", "java": "Java", "c": "C", "h": "C", "cpp": "C++", "c++": "C++",
      "cc": "C++", "hpp": "C++", "cs": "C#", "csharp": "C#", "objc": "Objective-C",
      "objective-c": "Objective-C", "php": "PHP", "sh": "Shell", "bash": "Bash", "zsh": "Zsh",
      "shell": "Shell", "console": "Console", "fish": "Fish", "ps1": "PowerShell",
      "powershell": "PowerShell", "sql": "SQL", "json": "JSON", "jsonc": "JSON", "json5": "JSON",
      "yaml": "YAML", "yml": "YAML", "toml": "TOML", "ini": "INI", "xml": "XML", "html": "HTML",
      "svg": "SVG", "vue": "Vue", "css": "CSS", "scss": "SCSS", "less": "Less", "md": "Markdown",
      "markdown": "Markdown", "diff": "Diff", "patch": "Diff", "dockerfile": "Dockerfile",
      "docker": "Dockerfile", "makefile": "Makefile", "make": "Makefile", "lua": "Lua",
      "dart": "Dart", "scala": "Scala", "r": "R", "mermaid": "Mermaid", "graphql": "GraphQL",
      "proto": "Protobuf", "protobuf": "Protobuf", "tex": "TeX", "latex": "LaTeX",
    ]
    if let name = names[language] { return name }
    return language.prefix(1).uppercased() + language.dropFirst()
  }

  struct Spec {
    var lineComments: [String] = []
    var blockComments: [(String, String)] = []
    var strings: [String] = ["\"", "'"]
    var keywords: Set<String> = []
    var literals: Set<String> = ["true", "false", "null"]
    var caseInsensitive = false
    var types = true
    var markup = false
    var diff = false
    var decorator: Character?
    var preprocessor = false
    var variables: Character?

    static func forLanguage(_ language: String) -> Spec? {
      switch language {
      case "swift":
        return Spec(
          lineComments: ["//"], blockComments: [("/*", "*/")], strings: ["\"\"\"", "\""],
          keywords: words("""
            actor any as associatedtype async await break case catch class continue convenience default defer deinit didSet do dynamic else enum extension fallthrough fileprivate final for func get guard if import in indirect infix init inout internal is lazy let mutating nonisolated nonmutating open operator optional override postfix precedencegroup prefix private protocol public repeat required rethrows return self Self set some static struct subscript super switch throw throws try typealias unowned var weak where while willSet consume borrowing consuming sending
            """), literals: ["true", "false", "nil"], decorator: "@", preprocessor: true)
      case "js", "javascript", "jsx", "mjs", "cjs", "ts", "typescript", "tsx":
        return Spec(
          lineComments: ["//"], blockComments: [("/*", "*/")], strings: ["`", "\"", "'"],
          keywords: words("""
            abstract as async await break case catch class const constructor continue debugger declare default delete do else enum export extends finally for from function get if implements import in instanceof interface keyof let namespace new of private protected public readonly return satisfies set static super switch this throw try type typeof var void while with yield
            """), literals: ["true", "false", "null", "undefined", "NaN", "Infinity"], decorator: "@")
      case "rs", "rust":
        return Spec(
          lineComments: ["//"], blockComments: [("/*", "*/")], strings: ["\""],
          keywords: words("""
            as async await break const continue crate dyn else enum extern fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait type unsafe use where while
            """), literals: ["true", "false", "None", "Some", "Ok", "Err"], decorator: "#")
      case "go", "golang":
        return Spec(
          lineComments: ["//"], blockComments: [("/*", "*/")], strings: ["`", "\"", "'"],
          keywords: words("""
            break case chan const continue default defer else fallthrough for func go goto if import interface map package range return select struct switch type var
            """), literals: ["true", "false", "nil", "iota"])
      case "c", "h", "cpp", "c++", "cc", "cxx", "hpp", "objc", "objective-c", "m", "mm":
        return Spec(
          lineComments: ["//"], blockComments: [("/*", "*/")], strings: ["\"", "'"],
          keywords: words("""
            auto break case char class const constexpr continue default delete do double else enum explicit extern float for friend goto if inline int long namespace new noexcept operator private protected public register return short signed sizeof static struct switch template this throw try typedef typename union unsigned using virtual void volatile while bool override final
            """), literals: ["true", "false", "NULL", "nullptr", "nil", "YES", "NO"], preprocessor: true)
      case "java", "kt", "kotlin", "kts", "scala", "cs", "csharp", "dart", "groovy":
        return Spec(
          lineComments: ["//"], blockComments: [("/*", "*/")], strings: ["\"\"\"", "\"", "'"],
          keywords: words("""
            abstract as async await base break case catch class companion const continue data def default do else enum extends final finally for foreach fun if implements import in interface internal is lateinit late let namespace new object open operator override package private protected public readonly record required return sealed static struct super switch this throw throws try typealias using val var void when where while with yield
            """), literals: ["true", "false", "null"], decorator: "@")
      case "php":
        return Spec(
          lineComments: ["//", "#"], blockComments: [("/*", "*/")],
          keywords: words("""
            abstract as break case catch class const continue declare default do echo else elseif enum extends final finally fn for foreach function global if implements include interface match namespace new private protected public readonly require return static switch throw trait try use var while yield
            """), literals: ["true", "false", "null", "TRUE", "FALSE", "NULL"], variables: "$")
      case "py", "python", "python3":
        return Spec(
          lineComments: ["#"], strings: ["\"\"\"", "'''", "\"", "'"],
          keywords: words("""
            and as assert async await break case class continue def del elif else except finally for from global if import in is lambda match nonlocal not or pass raise return try while with yield self cls
            """), literals: ["True", "False", "None"], decorator: "@")
      case "rb", "ruby":
        return Spec(
          lineComments: ["#"], strings: ["\"", "'"],
          keywords: words("""
            alias and begin break case class def do else elsif end ensure for if in module next not or redo rescue retry return self super then undef unless until when while yield require attr_accessor attr_reader
            """), literals: ["true", "false", "nil"])
      case "lua":
        return Spec(
          lineComments: ["--"], blockComments: [("--[[", "]]")],
          keywords: words("and break do else elseif end for function goto if in local not or repeat return then until while"),
          literals: ["true", "false", "nil"])
      case "sh", "bash", "zsh", "shell", "console", "fish", "ps1", "powershell", "dockerfile", "docker", "makefile", "make":
        return Spec(
          lineComments: ["#"], strings: ["\"", "'"],
          keywords: words("""
            if then else elif fi for while until do done case esac in function return local export source alias unset set echo exit cd sudo FROM RUN CMD COPY ADD ENV ARG WORKDIR EXPOSE ENTRYPOINT USER VOLUME LABEL
            """), literals: ["true", "false"], types: false, variables: "$")
      case "sql":
        return Spec(
          lineComments: ["--"], blockComments: [("/*", "*/")], strings: ["'", "\""],
          keywords: words("""
            add all alter and as asc begin between by case check column commit constraint create cross database default delete desc distinct drop else end exists foreign from full group having if in index inner insert into is join key left like limit not null offset on or order outer primary references returning right rollback select set table then transaction union unique update using values view when where with
            """), literals: ["true", "false", "null"], caseInsensitive: true, types: false)
      case "json", "jsonc", "json5":
        return Spec(lineComments: ["//"], blockComments: [("/*", "*/")], strings: ["\""], types: false)
      case "yaml", "yml", "toml", "ini", "conf", "properties", "env":
        return Spec(lineComments: ["#", ";"], strings: ["\"", "'"], literals: ["true", "false", "null", "yes", "no", "on", "off"], types: false)
      case "css", "scss", "less", "sass":
        return Spec(lineComments: ["//"], blockComments: [("/*", "*/")], keywords: words("important media import keyframes supports font-face"), literals: [], types: false, decorator: "@")
      case "html", "htm", "xml", "svg", "vue", "xhtml", "plist":
        return Spec(blockComments: [("<!--", "-->")], literals: [], types: false, markup: true)
      case "diff", "patch":
        return Spec(literals: [], types: false, diff: true)
      case "graphql", "gql", "proto", "protobuf":
        return Spec(
          lineComments: ["#", "//"], blockComments: [("/*", "*/")], strings: ["\""],
          keywords: words("query mutation subscription fragment on type input enum interface union schema scalar extend directive implements syntax package import message service rpc returns option repeated optional required map oneof"))
      default:
        return nil
      }
    }

    private static func words(_ list: String) -> Set<String> {
      Set(list.split(whereSeparator: { $0 == " " || $0 == "\n" }).map(String.init))
    }
  }

  private struct Scanner {
    let chars: [Character]
    let spec: Spec
    var i = 0
    var out: [Segment] = []
    var plain = ""

    init(chars: [Character], spec: Spec) {
      self.chars = chars
      self.spec = spec
    }

    mutating func run() -> [Segment] {
      if spec.diff { return diffLines() }
      if spec.markup { return markupSegments() }
      var lineStart = true
      while i < chars.count {
        let c = chars[i]
        if c.isNewline {
          plain.append(c)
          i += 1
          lineStart = true
          continue
        }
        if lineStart, spec.preprocessor, c == "#" {
          emit(until: lineEnd(from: i), .meta)
          continue
        }
        if c != " " && c != "\t" { lineStart = false }
        if let comment = spec.lineComments.first(where: { matches($0) }),
          !(comment == "#" && spec.decorator == "#" && next(1) == "[")
        {
          emit(until: lineEnd(from: i), .comment)
          continue
        }
        if let block = spec.blockComments.first(where: { matches($0.0) }) {
          emit(until: find(block.1, from: i + block.0.count) ?? chars.count, .comment)
          continue
        }
        if let quote = spec.strings.first(where: { matches($0) }) {
          emit(until: stringEnd(quote), .string)
          continue
        }
        if c.isASCII, c.isNumber, !previousIsIdentifier() {
          emit(until: numberEnd(), .number)
          continue
        }
        if let variable = spec.variables, c == variable, let n = next(1), n.isLetter || n == "_" || n == "{" {
          var j = i + 1
          if chars[j] == "{" {
            while j < chars.count, chars[j] != "}", !chars[j].isNewline { j += 1 }
            j = min(j + 1, chars.count)
          } else {
            while j < chars.count, chars[j].isLetter || chars[j].isNumber || chars[j] == "_" { j += 1 }
          }
          emit(until: j, .attribute)
          continue
        }
        if let decorator = spec.decorator, c == decorator, let n = next(1), n.isLetter || (decorator == "#" && n == "[") {
          var j = i + 1
          if chars[j] == "[" {
            while j < chars.count, chars[j] != "]", !chars[j].isNewline { j += 1 }
            j = min(j + 1, chars.count)
          } else {
            while j < chars.count, chars[j].isLetter || chars[j].isNumber || chars[j] == "_" || chars[j] == "-" { j += 1 }
          }
          emit(until: j, .meta)
          continue
        }
        if c.isLetter || c == "_" {
          var j = i + 1
          while j < chars.count, chars[j].isLetter || chars[j].isNumber || chars[j] == "_" { j += 1 }
          let word = String(chars[i..<j])
          let key = spec.caseInsensitive ? word.lowercased() : word
          if spec.keywords.contains(key) {
            emit(until: j, .keyword)
          } else if spec.literals.contains(key) {
            emit(until: j, .literal)
          } else if spec.types, let first = word.first, first.isUppercase, word.count > 1 {
            emit(until: j, .type)
          } else {
            plain += word
            i = j
          }
          continue
        }
        plain.append(c)
        i += 1
      }
      flushPlain()
      return out
    }

    func next(_ offset: Int) -> Character? { i + offset < chars.count ? chars[i + offset] : nil }

    func matches(_ token: String) -> Bool {
      var k = i
      for ch in token {
        guard k < chars.count, chars[k] == ch else { return false }
        k += 1
      }
      return true
    }

    func previousIsIdentifier() -> Bool {
      guard i > 0 else { return false }
      let p = chars[i - 1]
      return p.isLetter || p == "_" || p.isNumber
    }

    func numberEnd() -> Int {
      var j = i + 1
      while j < chars.count {
        let c = chars[j]
        if c.isLetter || c.isNumber || c == "_" {
          j += 1
        } else if c == ".", j + 1 < chars.count, chars[j + 1].isNumber {
          j += 1
        } else if (c == "+" || c == "-"), chars[j - 1] == "e" || chars[j - 1] == "E", chars[i] != "0" || i + 1 >= chars.count || (chars[i + 1] != "x" && chars[i + 1] != "X") {
          j += 1
        } else {
          break
        }
      }
      return j
    }

    func lineEnd(from start: Int) -> Int {
      var j = start
      while j < chars.count, !chars[j].isNewline { j += 1 }
      return j
    }

    func find(_ token: String, from start: Int) -> Int? {
      let t = Array(token)
      guard !t.isEmpty else { return nil }
      var j = start
      while j + t.count <= chars.count {
        if chars[j] == t[0], Array(chars[j..<(j + t.count)]) == t { return j + t.count }
        j += 1
      }
      return nil
    }

    func stringEnd(_ quote: String) -> Int {
      let q = Array(quote)
      let multiline = q.count == 3 || quote == "`"
      var j = i + q.count
      while j < chars.count {
        let c = chars[j]
        if c == "\\" {
          j += 2
          continue
        }
        if c.isNewline, !multiline { return j }
        if c == q[0], j + q.count <= chars.count, Array(chars[j..<(j + q.count)]) == q { return j + q.count }
        j += 1
      }
      return chars.count
    }

    mutating func emit(until end: Int, _ token: RichToken) {
      flushPlain()
      let stop = max(min(end, chars.count), i + 1)
      out.append(Segment(text: String(chars[i..<stop]), token: token))
      i = stop
    }

    mutating func flushPlain() {
      guard !plain.isEmpty else { return }
      out.append(Segment(text: plain, token: nil))
      plain = ""
    }

    mutating func diffLines() -> [Segment] {
      let text = String(chars)
      var lines: [Substring] = []
      var separators: [String] = []
      var start = text.startIndex
      for index in text.indices where text[index].isNewline {
        lines.append(text[start..<index])
        separators.append(String(text[index]))
        start = text.index(after: index)
      }
      lines.append(text[start...])
      for (index, line) in lines.enumerated() {
        let token: RichToken?
        if line.hasPrefix("+++") || line.hasPrefix("---") || line.hasPrefix("diff ") || line.hasPrefix("index ") {
          token = .meta
        } else if line.hasPrefix("@@") {
          token = .keyword
        } else if line.hasPrefix("+") {
          token = .inserted
        } else if line.hasPrefix("-") {
          token = .deleted
        } else {
          token = nil
        }
        out.append(Segment(text: String(line) + (index < separators.count ? separators[index] : ""), token: token))
      }
      return out
    }

    mutating func markupSegments() -> [Segment] {
      while i < chars.count {
        if matches("<!--") {
          emit(until: find("-->", from: i + 4) ?? chars.count, .comment)
          continue
        }
        if chars[i] == "<", let n = next(1), n.isLetter || n == "/" || n == "!" || n == "?" {
          var j = i + 1
          if chars[j] == "/" || chars[j] == "!" || chars[j] == "?" { j += 1 }
          while j < chars.count, chars[j].isLetter || chars[j].isNumber || chars[j] == "-" || chars[j] == ":" || chars[j] == "_" { j += 1 }
          emit(until: j, .tag)
          while i < chars.count, chars[i] != ">", chars[i] != "<" {
            let c = chars[i]
            if c == "\"" || c == "'" {
              var k = i + 1
              while k < chars.count, chars[k] != c { k += 1 }
              emit(until: min(k + 1, chars.count), .string)
            } else if c.isLetter {
              var k = i
              while k < chars.count, chars[k].isLetter || chars[k].isNumber || chars[k] == "-" || chars[k] == ":" || chars[k] == "_" || chars[k] == "." { k += 1 }
              emit(until: k, .attribute)
            } else if c == "/" || c == "?" {
              emit(until: i + 1, .tag)
            } else {
              plain.append(c)
              i += 1
            }
          }
          if i < chars.count, chars[i] == ">" { emit(until: i + 1, .tag) }
          continue
        }
        if chars[i] == "&" {
          var j = i + 1
          while j < chars.count, j - i < 12, chars[j].isLetter || chars[j].isNumber || chars[j] == "#" { j += 1 }
          if j < chars.count, chars[j] == ";", j > i + 1 {
            emit(until: j + 1, .literal)
            continue
          }
        }
        plain.append(chars[i])
        i += 1
      }
      flushPlain()
      return out
    }
  }
}
