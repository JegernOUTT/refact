import Foundation

/// Lightweight lexical highlighting for the read-only viewer. It colors comments, strings,
/// numbers, keywords and capitalized type names for the languages the engine reports in
/// `language`; it is not a parser and does not claim semantic accuracy.
enum FilesSyntaxKind: Equatable, Hashable, Sendable {
  case keyword
  case string
  case comment
  case number
  case type
  case attribute
}

struct FilesSyntaxToken: Equatable, Hashable, Sendable {
  var text: String
  var kind: FilesSyntaxKind?
}

struct FilesLanguageSpec: Sendable {
  var lineComments: [String] = []
  var blockComment: (open: String, close: String)?
  var quotes: Set<UInt8> = [UInt8(ascii: "\""), UInt8(ascii: "'")]
  /// Delimiters of strings that may span lines: triple quotes and backtick templates.
  var multilineStrings: [String] = []
  var keywords: Set<String> = []
  var caseInsensitiveKeywords = false
  var capitalizedTypes = false
  var markup = false
  /// `key:` / `key =` at line start colored as attributes (YAML, TOML).
  var keyedLines = false
  var markdown = false
  var lineInstructions = false
}

enum FilesSyntax {
  /// Highlighting is skipped above these limits to keep large files responsive.
  static let maxBytes = 512 * 1024
  static let maxLines = 20_000

  static let tripleDouble = "\"\"\""
  static let tripleSingle = "\u{27}\u{27}\u{27}"

  static func shouldHighlight(_ text: String, language: String?) -> Bool {
    spec(for: language) != nil && text.utf8.count <= maxBytes && lineCount(text) <= maxLines
  }

  static func lineCount(_ text: String) -> Int {
    var count = 1
    for byte in text.utf8 where byte == UInt8(ascii: "\n") { count += 1 }
    return count
  }

  /// Splits on `\n`, dropping a trailing `\r` per line; a final newline yields an empty last
  /// line, like the web editor.
  static func lines(_ text: String) -> [String] {
    // Split on scalars: as Characters, "\r\n" is one grapheme that never equals "\n".
    text.unicodeScalars.split(separator: "\n", omittingEmptySubsequences: false).map { line in
      var scalars = String.UnicodeScalarView(line)
      if scalars.last == "\r" { scalars.removeLast() }
      return String(scalars)
    }
  }

  static func highlight(_ text: String, language: String?) -> [[FilesSyntaxToken]] {
    let rows = lines(text)
    guard let spec = spec(for: language) else {
      return rows.map { [FilesSyntaxToken(text: $0, kind: nil)] }
    }
    var state = State.normal
    return rows.map { line in tokenize(line, spec: spec, state: &state) }
  }

  enum State: Equatable {
    case normal
    case blockComment
    case multilineString(String)
    case fencedCode
  }

  static func tokenize(_ line: String, spec: FilesLanguageSpec, state: inout State)
    -> [FilesSyntaxToken]
  {
    var lexer = Lexer(bytes: Array(line.utf8), spec: spec)
    lexer.run(state: &state)
    return lexer.tokens.isEmpty ? [FilesSyntaxToken(text: "", kind: nil)] : lexer.tokens
  }

  private struct Lexer {
    let bytes: [UInt8]
    let spec: FilesLanguageSpec
    var tokens: [FilesSyntaxToken] = []
    var index = 0
    var plainStart = 0
    var lineStartWord = true

    init(bytes: [UInt8], spec: FilesLanguageSpec) {
      self.bytes = bytes
      self.spec = spec
    }

    mutating func emit(_ range: Range<Int>, _ kind: FilesSyntaxKind?) {
      guard !range.isEmpty else { return }
      let text = String(decoding: bytes[range], as: UTF8.self)
      if let last = tokens.last, last.kind == kind {
        tokens[tokens.count - 1].text += text
      } else {
        tokens.append(FilesSyntaxToken(text: text, kind: kind))
      }
    }

    func matches(_ token: String, at position: Int) -> Bool {
      let pattern = Array(token.utf8)
      guard !pattern.isEmpty, position + pattern.count <= bytes.count else { return false }
      return bytes[position..<position + pattern.count].elementsEqual(pattern)
    }

    mutating func run(state: inout State) {
      if spec.markdown {
        markdownLine(state: &state)
        return
      }
      switch state {
      case .blockComment:
        guard let close = spec.blockComment?.close,
          let end = FilesSyntax.find(close, in: bytes, from: 0)
        else {
          emit(0..<bytes.count, .comment)
          return
        }
        emit(0..<end + close.utf8.count, .comment)
        index = end + close.utf8.count
        state = .normal
      case .multilineString(let delimiter):
        guard let end = FilesSyntax.findUnescaped(delimiter, in: bytes, from: 0) else {
          emit(0..<bytes.count, .string)
          return
        }
        emit(0..<end + delimiter.utf8.count, .string)
        index = end + delimiter.utf8.count
        state = .normal
      default:
        break
      }
      plainStart = index
      if spec.keyedLines, index == 0 { keyPrefix() }
      while index < bytes.count {
        if step(state: &state) { return }
      }
      emit(plainStart..<bytes.count, nil)
    }

    private mutating func markdownLine(state: inout State) {
      var start = 0
      while start < bytes.count, bytes[start] == UInt8(ascii: " ") { start += 1 }
      let fence = matches("```", at: start) || matches("~~~", at: start)
      if fence {
        state = state == .fencedCode ? .normal : .fencedCode
        emit(0..<bytes.count, .string)
      } else if state == .fencedCode {
        emit(0..<bytes.count, .string)
      } else if start < bytes.count, bytes[start] == UInt8(ascii: "#") {
        emit(0..<bytes.count, .keyword)
      } else if start < bytes.count, bytes[start] == UInt8(ascii: ">") {
        emit(0..<bytes.count, .comment)
      } else {
        emit(0..<bytes.count, nil)
      }
    }

    private mutating func keyPrefix() {
      var keyStart = 0
      while keyStart < bytes.count,
        bytes[keyStart] == UInt8(ascii: " ") || bytes[keyStart] == UInt8(ascii: "-")
      {
        keyStart += 1
      }
      var keyEnd = keyStart
      while keyEnd < bytes.count, FilesSyntax.isKeyByte(bytes[keyEnd]) { keyEnd += 1 }
      var separator = keyEnd
      while separator < bytes.count, bytes[separator] == UInt8(ascii: " ") { separator += 1 }
      guard keyEnd > keyStart, separator < bytes.count,
        bytes[separator] == UInt8(ascii: ":") || bytes[separator] == UInt8(ascii: "=")
      else { return }
      emit(0..<keyStart, nil)
      emit(keyStart..<keyEnd, .attribute)
      index = keyEnd
      plainStart = keyEnd
    }

    /// Consumes one construct; returns true when the rest of the line was emitted.
    private mutating func step(state: inout State) -> Bool {
      let byte = bytes[index]
      if spec.lineComments.contains(where: { matches($0, at: index) }) {
        emit(plainStart..<index, nil)
        emit(index..<bytes.count, .comment)
        return true
      }
      if let block = spec.blockComment, matches(block.open, at: index) {
        emit(plainStart..<index, nil)
        let bodyStart = index + block.open.utf8.count
        guard let end = FilesSyntax.find(block.close, in: bytes, from: bodyStart) else {
          emit(index..<bytes.count, .comment)
          state = .blockComment
          return true
        }
        emit(index..<end + block.close.utf8.count, .comment)
        index = end + block.close.utf8.count
        plainStart = index
        return false
      }
      if let delimiter = spec.multilineStrings.first(where: { matches($0, at: index) }) {
        emit(plainStart..<index, nil)
        let bodyStart = index + delimiter.utf8.count
        guard let end = FilesSyntax.findUnescaped(delimiter, in: bytes, from: bodyStart) else {
          emit(index..<bytes.count, .string)
          state = .multilineString(delimiter)
          return true
        }
        emit(index..<end + delimiter.utf8.count, .string)
        index = end + delimiter.utf8.count
        plainStart = index
        return false
      }
      if spec.quotes.contains(byte) {
        emit(plainStart..<index, nil)
        var end = index + 1
        while end < bytes.count, bytes[end] != byte {
          end += bytes[end] == UInt8(ascii: "\\") ? 2 : 1
        }
        let stop = min(end + 1, bytes.count)
        emit(index..<stop, .string)
        index = stop
        plainStart = index
        return false
      }
      if FilesSyntax.isDigit(byte), index == 0 || !FilesSyntax.isIdentifierByte(bytes[index - 1]) {
        emit(plainStart..<index, nil)
        var end = index + 1
        while end < bytes.count,
          FilesSyntax.isIdentifierByte(bytes[end])
            || (bytes[end] == UInt8(ascii: ".") && end + 1 < bytes.count
              && FilesSyntax.isDigit(bytes[end + 1]))
        {
          end += 1
        }
        emit(index..<end, .number)
        index = end
        plainStart = index
        lineStartWord = false
        return false
      }
      if FilesSyntax.isIdentifierStart(byte) {
        var end = index + 1
        while end < bytes.count, FilesSyntax.isIdentifierByte(bytes[end]) { end += 1 }
        if let kind = classify(start: index, end: end) {
          emit(plainStart..<index, nil)
          emit(index..<end, kind)
          plainStart = end
        }
        index = end
        lineStartWord = false
        return false
      }
      if byte != UInt8(ascii: " ") && byte != UInt8(ascii: "\t") { lineStartWord = false }
      index += 1
      return false
    }

    private func classify(start: Int, end: Int) -> FilesSyntaxKind? {
      let word = String(decoding: bytes[start..<end], as: UTF8.self)
      if spec.markup {
        let previous = start > 0 ? bytes[start - 1] : 0
        let closing =
          previous == UInt8(ascii: "/") && start > 1 && bytes[start - 2] == UInt8(ascii: "<")
        if previous == UInt8(ascii: "<") || closing { return .keyword }
        if end < bytes.count, bytes[end] == UInt8(ascii: "=") { return .attribute }
        return nil
      }
      if spec.lineInstructions {
        return lineStartWord && spec.keywords.contains(word) ? .keyword : nil
      }
      if spec.keywords.contains(spec.caseInsensitiveKeywords ? word.lowercased() : word) {
        return .keyword
      }
      if spec.capitalizedTypes, let first = word.utf8.first, first >= UInt8(ascii: "A"),
        first <= UInt8(ascii: "Z")
      {
        return .type
      }
      return nil
    }
  }

  static func find(_ token: String, in bytes: [UInt8], from start: Int) -> Int? {
    let pattern = Array(token.utf8)
    guard !pattern.isEmpty, bytes.count >= pattern.count, start <= bytes.count - pattern.count
    else { return nil }
    var position = max(0, start)
    while position <= bytes.count - pattern.count {
      if bytes[position] == pattern[0],
        bytes[position..<position + pattern.count].elementsEqual(pattern)
      {
        return position
      }
      position += 1
    }
    return nil
  }

  static func findUnescaped(_ token: String, in bytes: [UInt8], from start: Int) -> Int? {
    var position = start
    while let found = find(token, in: bytes, from: position) {
      var slashes = 0
      var back = found - 1
      while back >= start, bytes[back] == UInt8(ascii: "\\") {
        slashes += 1
        back -= 1
      }
      if slashes % 2 == 0 { return found }
      position = found + 1
    }
    return nil
  }

  static func isDigit(_ byte: UInt8) -> Bool {
    byte >= UInt8(ascii: "0") && byte <= UInt8(ascii: "9")
  }

  static func isIdentifierStart(_ byte: UInt8) -> Bool {
    (byte >= UInt8(ascii: "a") && byte <= UInt8(ascii: "z"))
      || (byte >= UInt8(ascii: "A") && byte <= UInt8(ascii: "Z")) || byte == UInt8(ascii: "_")
      || byte == UInt8(ascii: "$") || byte == UInt8(ascii: "@") || byte >= 0x80
  }

  static func isIdentifierByte(_ byte: UInt8) -> Bool {
    isIdentifierStart(byte) || isDigit(byte)
  }

  static func isKeyByte(_ byte: UInt8) -> Bool {
    isIdentifierByte(byte) || byte == UInt8(ascii: "-") || byte == UInt8(ascii: ".")
      || byte == UInt8(ascii: "\"")
  }

  // MARK: Languages

  static func spec(for language: String?) -> FilesLanguageSpec? {
    guard let language = language?.lowercased() else { return nil }
    var spec = FilesLanguageSpec(lineComments: ["//"], blockComment: ("/*", "*/"))
    switch language {
    case "rust":
      spec.quotes = [UInt8(ascii: "\"")]
      spec.keywords = words(
        "as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while"
      )
      spec.capitalizedTypes = true
    case "swift":
      spec.quotes = [UInt8(ascii: "\"")]
      spec.multilineStrings = [tripleDouble]
      spec.keywords = words(
        "actor any associatedtype async await break case catch class continue default defer deinit do else enum extension fallthrough false fileprivate final for func guard if import in init inout internal is let nil nonisolated open operator override private protocol public repeat rethrows return self Self some static struct subscript super switch throw throws true try typealias var weak where while"
      )
      spec.capitalizedTypes = true
    case "javascript", "javascriptreact", "typescript", "typescriptreact":
      spec.multilineStrings = ["`"]
      spec.keywords = words(
        "abstract as async await break case catch class const continue debugger declare default delete do else enum export extends false finally for from function get if implements import in instanceof interface keyof let new null of private protected public readonly return set static super switch this throw true try type typeof undefined var void while with yield"
      )
      spec.capitalizedTypes = language.hasPrefix("typescript")
    case "go":
      spec.multilineStrings = ["`"]
      spec.keywords = words(
        "break case chan const continue default defer else fallthrough false for func go goto if import interface iota map nil package range return select struct switch true type var"
      )
    case "c", "cpp":
      spec.keywords = words(
        "auto bool break case catch char class const constexpr continue default define delete do double else endif enum explicit extern false float for friend goto if ifdef ifndef include inline int long namespace new noexcept nullptr operator pragma private protected public return short signed sizeof static struct switch template this throw true try typedef typename union unsigned using virtual void volatile while"
      )
    case "csharp", "java":
      spec.keywords = words(
        "abstract as base bool boolean break byte case catch char class const continue default do double else enum extends false final finally float for foreach if implements import in int interface internal is long namespace new null override package private protected public readonly record return sealed short static string super switch this throw throws true try using var virtual void volatile while"
      )
      spec.capitalizedTypes = true
    case "kotlin":
      spec.multilineStrings = [tripleDouble]
      spec.keywords = words(
        "as break class companion continue data do else false for fun if import in interface is null object override package private protected public return sealed super this throw true try typealias val var when while"
      )
      spec.capitalizedTypes = true
    case "php":
      spec.lineComments = ["//", "#"]
      spec.keywords = words(
        "abstract array as break case catch class const continue default do echo else elseif extends false final for foreach function if implements interface namespace new null private protected public return static switch throw true try use while"
      )
    case "css", "scss":
      spec.lineComments = language == "scss" ? ["//"] : []
      spec.keywords = words("important media import include mixin extend if else each for")
    case "python":
      return FilesLanguageSpec(
        lineComments: ["#"], multilineStrings: [tripleDouble, tripleSingle],
        keywords: words(
          "and as assert async await break case class continue def del elif else except False finally for from global if import in is lambda match None nonlocal not or pass raise return self True try while with yield"
        ), capitalizedTypes: true)
    case "ruby":
      return FilesLanguageSpec(
        lineComments: ["#"],
        keywords: words(
          "alias and begin break case class def defined do else elsif end ensure false for if in module next nil not or redo rescue retry return self super then true undef unless until when while yield"
        ), capitalizedTypes: true)
    case "lua":
      return FilesLanguageSpec(
        lineComments: ["--"], blockComment: ("--[[", "]]"),
        keywords: words(
          "and break do else elseif end false for function goto if in local nil not or repeat return then true until while"
        ))
    case "r":
      return FilesLanguageSpec(
        lineComments: ["#"],
        keywords: words("break else FALSE for function if in Inf NA NaN next NULL repeat return TRUE while"))
    case "shellscript":
      return FilesLanguageSpec(
        lineComments: ["#"],
        keywords: words(
          "case do done elif else esac exit export fi for function if in local readonly return select set shift then time unset until while"
        ))
    case "sql":
      return FilesLanguageSpec(
        lineComments: ["--"], blockComment: ("/*", "*/"),
        keywords: words(
          "add all alter and as between by case create default delete distinct drop else end exists foreign from group having in index inner insert into is join key left like limit not null offset on or order outer primary references right select set table then union update values view when where"
        ), caseInsensitiveKeywords: true)
    case "json":
      return FilesLanguageSpec(quotes: [UInt8(ascii: "\"")], keywords: words("true false null"))
    case "yaml":
      return FilesLanguageSpec(
        lineComments: ["#"], keywords: words("true false null yes no on off"), keyedLines: true)
    case "toml":
      return FilesLanguageSpec(
        lineComments: ["#"], multilineStrings: [tripleDouble, tripleSingle],
        keywords: words("true false"), keyedLines: true)
    case "html", "xml":
      return FilesLanguageSpec(blockComment: ("<!--", "-->"), markup: true)
    case "markdown":
      return FilesLanguageSpec(markdown: true)
    case "dockerfile":
      return FilesLanguageSpec(
        lineComments: ["#"],
        keywords: words(
          "ADD ARG AS CMD COPY ENTRYPOINT ENV EXPOSE FROM HEALTHCHECK LABEL ONBUILD RUN SHELL STOPSIGNAL USER VOLUME WORKDIR"
        ), lineInstructions: true)
    case "makefile":
      return FilesLanguageSpec(
        lineComments: ["#"],
        keywords: words("define else endef endif export ifdef ifeq ifndef ifneq include"))
    default:
      return nil
    }
    return spec
  }

  private static func words(_ list: String) -> Set<String> {
    Set(list.split(separator: " ").map(String.init))
  }
}
