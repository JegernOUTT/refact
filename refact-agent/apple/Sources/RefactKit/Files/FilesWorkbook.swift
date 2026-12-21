import Compression
import Foundation

/// Native, bounded reader for the engine `workbook_data` payload (base64 XLSX bytes).
/// Cell semantics mirror web `WorkbookFilePreview`, which calls read-excel-file 9.3 with
/// `{ trim: false, parseNumber: (n) => n }` and renders cells through `cellText`.
/// No scripts, formulas, external relationships, DTDs or network access are ever evaluated.
struct FilesWorkbookLimits: Equatable, Sendable {
  var maxArchiveBytes: Int
  var maxEntries: Int
  var maxEntryBytes: Int
  var maxTotalBytes: Int
  var maxSheets: Int
  var maxRows: Int
  var maxColumns: Int
  var maxSharedStrings: Int

  static let standard = FilesWorkbookLimits(
    maxArchiveBytes: 64 << 20, maxEntries: 20_000, maxEntryBytes: 128 << 20,
    maxTotalBytes: 256 << 20, maxSheets: 512, maxRows: 100_000, maxColumns: 1_024,
    maxSharedStrings: 2_000_000)

  static let compact = FilesWorkbookLimits(
    maxArchiveBytes: 4 << 20, maxEntries: 4_000, maxEntryBytes: 12 << 20,
    maxTotalBytes: 32 << 20, maxSheets: 64, maxRows: 500, maxColumns: 26,
    maxSharedStrings: 100_000)

  static var platformDefault: FilesWorkbookLimits {
    #if os(watchOS)
      compact
    #else
      standard
    #endif
  }
}

enum FilesWorkbookError: Error, Equatable, LocalizedError {
  case invalidBase64
  case notArchive
  case unsupported(String)
  case tooLarge(String)
  case corrupt(String)
  case missingPart(String)
  case invalidSpreadsheet(String)

  var errorDescription: String? {
    switch self {
    case .invalidBase64: "The workbook payload is not valid base64."
    case .notArchive: "The file is not a valid XLSX (ZIP) archive."
    case .unsupported(let detail): "Unsupported workbook: \(detail)."
    case .tooLarge(let detail): "The workbook is too large to preview here: \(detail)."
    case .corrupt(let detail): "The workbook archive is corrupt: \(detail)."
    case .missingPart(let part): "The workbook is missing \(part)."
    case .invalidSpreadsheet(let detail): detail
    }
  }
}

struct FilesWorkbookSheet: Equatable, Sendable {
  var name: String
  var rows: [[String]]
  var truncatedRows = false
  var truncatedColumns = false

  var columnCount: Int { rows.reduce(0) { max($0, $1.count) } }

  func limitNotice(limits: FilesWorkbookLimits) -> String? {
    var parts: [String] = []
    if truncatedRows { parts.append("first \(limits.maxRows.formatted()) rows") }
    if truncatedColumns { parts.append("first \(limits.maxColumns.formatted()) columns") }
    guard !parts.isEmpty else { return nil }
    return "Preview limited to the " + parts.joined(separator: " and ") + "."
  }
}

// MARK: - ZIP

struct FilesZipArchive: Sendable {
  struct Entry: Equatable, Sendable {
    var name: String
    var flags: UInt16
    var method: UInt16
    var crc: UInt32
    var compressedSize: Int
    var uncompressedSize: Int
    var localOffset: Int
  }

  let bytes: [UInt8]
  let entries: [String: Entry]

  init(bytes: [UInt8], limits: FilesWorkbookLimits) throws {
    guard bytes.count <= limits.maxArchiveBytes else {
      throw FilesWorkbookError.tooLarge("\(bytes.count) byte archive exceeds \(limits.maxArchiveBytes) bytes")
    }
    guard bytes.count >= 22, Self.u32(bytes, 0) == 0x0403_4b50 || Self.u32(bytes, 0) == 0x0605_4b50
    else { throw FilesWorkbookError.notArchive }
    let floor = max(0, bytes.count - 22 - 0xFFFF)
    var eocd: Int?
    var index = bytes.count - 22
    while index >= floor {
      if Self.u32(bytes, index) == 0x0605_4b50 {
        eocd = index
        break
      }
      index -= 1
    }
    guard let eocd else { throw FilesWorkbookError.notArchive }
    let total = Int(Self.u16(bytes, eocd + 10))
    func field(_ offset: Int) throws -> Int {
      let raw = Self.u32(bytes, offset)
      guard raw != UInt32.max else { throw FilesWorkbookError.unsupported("ZIP64 archives") }
      guard let value = Int(exactly: raw) else { throw FilesWorkbookError.tooLarge("archive field exceeds device limits") }
      return value
    }
    let directorySize = try field(eocd + 12)
    let directoryOffset = try field(eocd + 16)
    guard total != 0xFFFF else { throw FilesWorkbookError.unsupported("ZIP64 archives") }
    guard total <= limits.maxEntries else {
      throw FilesWorkbookError.tooLarge("\(total) archive entries exceed \(limits.maxEntries)")
    }
    guard directoryOffset <= eocd, directorySize <= eocd - directoryOffset else {
      throw FilesWorkbookError.corrupt("central directory is out of bounds")
    }
    var entries: [String: Entry] = [:]
    var cursor = directoryOffset
    for _ in 0..<total {
      guard cursor + 46 <= eocd, Self.u32(bytes, cursor) == 0x0201_4b50 else {
        throw FilesWorkbookError.corrupt("invalid central directory record")
      }
      let nameLength = Int(Self.u16(bytes, cursor + 28))
      let extraLength = Int(Self.u16(bytes, cursor + 30))
      let commentLength = Int(Self.u16(bytes, cursor + 32))
      let nameEnd = cursor + 46 + nameLength
      guard nameEnd <= eocd else { throw FilesWorkbookError.corrupt("entry name is out of bounds") }
      let name = String(decoding: bytes[(cursor + 46)..<nameEnd], as: UTF8.self)
      let entry = Entry(
        name: name, flags: Self.u16(bytes, cursor + 8), method: Self.u16(bytes, cursor + 10),
        crc: Self.u32(bytes, cursor + 16), compressedSize: try field(cursor + 20),
        uncompressedSize: try field(cursor + 24), localOffset: try field(cursor + 42))
      entries[Self.key(name)] = entry
      cursor = nameEnd + extraLength + commentLength
    }
    self.bytes = bytes
    self.entries = entries
  }

  static func key(_ name: String) -> String {
    var trimmed = Substring(name)
    while trimmed.first == "/" { trimmed = trimmed.dropFirst() }
    return trimmed.lowercased()
  }

  func entry(_ name: String) -> Entry? { entries[Self.key(name)] }

  func extract(_ name: String, limits: FilesWorkbookLimits) throws -> [UInt8] {
    guard let entry = entry(name) else { throw FilesWorkbookError.missingPart(name) }
    guard entry.flags & 0x1 == 0 else { throw FilesWorkbookError.unsupported("encrypted workbooks") }
    guard entry.uncompressedSize <= limits.maxEntryBytes else {
      throw FilesWorkbookError.tooLarge(
        "\(entry.name) expands to \(entry.uncompressedSize) bytes (limit \(limits.maxEntryBytes))")
    }
    let header = entry.localOffset
    guard header <= bytes.count - 30, Self.u32(bytes, header) == 0x0403_4b50 else {
      throw FilesWorkbookError.corrupt("invalid local header for \(entry.name)")
    }
    let start = header + 30 + Int(Self.u16(bytes, header + 26)) + Int(Self.u16(bytes, header + 28))
    guard entry.compressedSize <= bytes.count - start else { throw FilesWorkbookError.corrupt("\(entry.name) is truncated") }
    let end = start + entry.compressedSize
    let output: [UInt8]
    switch entry.method {
    case 0:
      guard entry.compressedSize == entry.uncompressedSize else {
        throw FilesWorkbookError.corrupt("\(entry.name) has inconsistent stored sizes")
      }
      output = Array(bytes[start..<end])
    case 8:
      output = try Self.inflate(bytes[start..<end], expected: entry.uncompressedSize, name: entry.name)
    default:
      throw FilesWorkbookError.unsupported("compression method \(entry.method) in \(entry.name)")
    }
    guard Self.crc32(output) == entry.crc else {
      throw FilesWorkbookError.corrupt("checksum mismatch in \(entry.name)")
    }
    return output
  }

  static func inflate(_ source: ArraySlice<UInt8>, expected: Int, name: String) throws -> [UInt8] {
    if expected == 0 { return [] }
    guard !source.isEmpty else { throw FilesWorkbookError.corrupt("\(name) has no compressed data") }
    var output = [UInt8](repeating: 0, count: expected + 1)
    let written = source.withUnsafeBufferPointer { input in
      output.withUnsafeMutableBufferPointer { buffer in
        compression_decode_buffer(
          buffer.baseAddress!, buffer.count, input.baseAddress!, input.count, nil, COMPRESSION_ZLIB)
      }
    }
    guard written == expected else {
      throw FilesWorkbookError.corrupt("\(name) does not inflate to its declared size")
    }
    output.removeLast()
    return output
  }

  private static let crcTable: [UInt32] = (0..<256).map { value in
    var crc = UInt32(value)
    for _ in 0..<8 { crc = crc & 1 == 1 ? 0xEDB8_8320 ^ (crc >> 1) : crc >> 1 }
    return crc
  }

  static func crc32(_ bytes: [UInt8]) -> UInt32 {
    var crc: UInt32 = 0xFFFF_FFFF
    for byte in bytes { crc = crcTable[Int((crc ^ UInt32(byte)) & 0xFF)] ^ (crc >> 8) }
    return crc ^ 0xFFFF_FFFF
  }

  static func u16(_ bytes: [UInt8], _ offset: Int) -> UInt16 {
    guard offset >= 0, offset + 2 <= bytes.count else { return 0 }
    return UInt16(bytes[offset]) | UInt16(bytes[offset + 1]) << 8
  }

  static func u32(_ bytes: [UInt8], _ offset: Int) -> UInt32 {
    guard offset >= 0, offset + 4 <= bytes.count else { return 0 }
    return UInt32(bytes[offset]) | UInt32(bytes[offset + 1]) << 8 | UInt32(bytes[offset + 2]) << 16
      | UInt32(bytes[offset + 3]) << 24
  }
}

// MARK: - XML

final class FilesXMLScanner: NSObject, XMLParserDelegate {
  enum Stop: Error { case finished }

  private let open: (String, [String: String]) throws -> Void
  private let close: (String) throws -> Void
  private let text: (String) throws -> Void
  private var failure: Error?

  private init(
    open: @escaping (String, [String: String]) throws -> Void, close: @escaping (String) throws -> Void,
    text: @escaping (String) throws -> Void
  ) {
    self.open = open
    self.close = close
    self.text = text
  }

  static func scan(
    _ bytes: [UInt8], part: String, open: @escaping (String, [String: String]) throws -> Void,
    close: @escaping (String) throws -> Void = { _ in }, text: @escaping (String) throws -> Void = { _ in }
  ) throws {
    if contains(bytes, "<!DOCTYPE") || contains(bytes, "<!ENTITY") {
      throw FilesWorkbookError.unsupported("XML document type declarations in \(part)")
    }
    let scanner = FilesXMLScanner(open: open, close: close, text: text)
    let parser = XMLParser(data: Data(bytes))
    parser.shouldResolveExternalEntities = false
    parser.shouldProcessNamespaces = false
    parser.delegate = scanner
    let ok = parser.parse()
    if let failure = scanner.failure {
      if case Stop.finished = failure { return }
      throw failure
    }
    guard ok else {
      throw FilesWorkbookError.invalidSpreadsheet(
        "Invalid XML in \(part): \(parser.parserError?.localizedDescription ?? "parse error")")
    }
  }

  private static func contains(_ bytes: [UInt8], _ needle: String) -> Bool {
    let pattern = Array(needle.utf8)
    guard bytes.count >= pattern.count else { return false }
    var index = 0
    let last = bytes.count - pattern.count
    while index <= last {
      var offset = 0
      while offset < pattern.count, bytes[index + offset] == pattern[offset] { offset += 1 }
      if offset == pattern.count { return true }
      index += 1
    }
    return false
  }

  static func local(_ name: String) -> String {
    guard let colon = name.lastIndex(of: ":") else { return name }
    return String(name[name.index(after: colon)...])
  }

  private func run(_ parser: XMLParser, _ body: () throws -> Void) {
    guard failure == nil else { return }
    do { try body() } catch {
      failure = error
      parser.abortParsing()
    }
  }

  func parser(
    _ parser: XMLParser, didStartElement elementName: String, namespaceURI: String?,
    qualifiedName qName: String?, attributes attributeDict: [String: String] = [:]
  ) {
    run(parser) {
      var attributes: [String: String] = [:]
      for (key, value) in attributeDict where !key.hasPrefix("xmlns") {
        attributes[Self.local(key)] = value
      }
      try open(Self.local(elementName), attributes)
    }
  }

  func parser(
    _ parser: XMLParser, didEndElement elementName: String, namespaceURI: String?,
    qualifiedName qName: String?
  ) {
    run(parser) { try close(Self.local(elementName)) }
  }

  func parser(_ parser: XMLParser, foundCharacters string: String) {
    run(parser) { try text(string) }
  }

  func parser(_ parser: XMLParser, foundCDATA CDATABlock: Data) {
    run(parser) { try text(String(decoding: CDATABlock, as: UTF8.self)) }
  }

  func parser(_ parser: XMLParser, resolveExternalEntityName name: String, systemID: String?) -> Data? {
    nil
  }
}

// MARK: - Workbook

struct FilesWorkbookDocument: Sendable {
  struct Style: Equatable, Sendable {
    var numberFormatID: Int?
    var template: String?
  }

  let sheetNames: [String]
  let sheetPaths: [String?]
  let sharedStrings: [String]
  let styles: [Style]
  let epoch1904: Bool
  let limits: FilesWorkbookLimits
  private let archive: FilesZipArchive

  static func message(for error: Error) -> String {
    (error as? LocalizedError)?.errorDescription ?? error.localizedDescription
  }

  static func open(base64: String, limits: FilesWorkbookLimits = .platformDefault) throws -> Self {
    guard base64.utf8.count / 4 * 3 <= limits.maxArchiveBytes + 3 else {
      throw FilesWorkbookError.tooLarge("archive exceeds \(limits.maxArchiveBytes) bytes")
    }
    guard let data = Data(base64Encoded: base64) else { throw FilesWorkbookError.invalidBase64 }
    return try open(bytes: [UInt8](data), limits: limits)
  }

  static func open(bytes: [UInt8], limits: FilesWorkbookLimits = .platformDefault) throws -> Self {
    let archive = try FilesZipArchive(bytes: bytes, limits: limits)
    var budget = limits.maxTotalBytes
    func load(_ name: String) throws -> [UInt8] {
      if let entry = archive.entry(name), entry.uncompressedSize > budget {
        throw FilesWorkbookError.tooLarge("workbook parts exceed \(limits.maxTotalBytes) bytes")
      }
      let data = try archive.extract(name, limits: limits)
      budget -= data.count
      return data
    }

    var workbookPath = "xl/workbook.xml"
    if archive.entry("_rels/.rels") != nil {
      let rels = try relationships(load("_rels/.rels"), part: "_rels/.rels", base: "")
      if let office = rels.values.first(where: { $0.type.hasSuffix("/officeDocument") }) {
        workbookPath = office.target
      }
    }
    guard archive.entry(workbookPath) != nil else {
      throw FilesWorkbookError.missingPart("the workbook part (\(workbookPath))")
    }
    let directory = parentDirectory(workbookPath)
    let relsPath = (directory.isEmpty ? "" : directory + "/") + "_rels/"
      + (workbookPath.split(separator: "/").last.map(String.init) ?? "workbook.xml") + ".rels"
    let rels =
      archive.entry(relsPath) != nil
      ? try relationships(load(relsPath), part: relsPath, base: directory) : [:]

    var names: [String] = []
    var relationIDs: [String?] = []
    var epoch1904 = false
    try FilesXMLScanner.scan(load(workbookPath), part: workbookPath) { name, attributes in
      switch name {
      case "workbookPr":
        let value = attributes["date1904"]?.lowercased()
        epoch1904 = value == "1" || value == "true"
      case "sheet":
        guard names.count < limits.maxSheets else {
          throw FilesWorkbookError.tooLarge("more than \(limits.maxSheets) worksheets")
        }
        names.append(attributes["name"] ?? "Sheet\(names.count + 1)")
        relationIDs.append(attributes["id"])
      default: break
      }
    }
    let paths: [String?] = relationIDs.map { id in
      guard let id, let rel = rels[id], rel.type.hasSuffix("/worksheet") else { return nil }
      return rel.target
    }

    var shared: [String] = []
    if let path = rels.values.first(where: { $0.type.hasSuffix("/sharedStrings") })?.target,
      archive.entry(path) != nil
    {
      shared = try sharedStrings(load(path), part: path, limits: limits)
    }
    var styles: [Style] = []
    if let path = rels.values.first(where: { $0.type.hasSuffix("/styles") })?.target,
      archive.entry(path) != nil
    {
      styles = try parseStyles(load(path), part: path)
    }
    return FilesWorkbookDocument(
      sheetNames: names, sheetPaths: paths, sharedStrings: shared, styles: styles,
      epoch1904: epoch1904, limits: limits, archive: archive)
  }

  func sheet(at index: Int) throws -> FilesWorkbookSheet {
    guard sheetNames.indices.contains(index) else {
      throw FilesWorkbookError.invalidSpreadsheet("Worksheet \(index + 1) does not exist")
    }
    guard let path = sheetPaths[index] else { return FilesWorkbookSheet(name: sheetNames[index], rows: []) }
    let xml = try archive.extract(path, limits: limits)
    let builder = FilesWorkbookSheetBuilder(document: self)
    try FilesXMLScanner.scan(
      xml, part: path, open: builder.open, close: builder.close, text: builder.text)
    return builder.finish(name: sheetNames[index])
  }

  // MARK: Parts

  struct Relationship: Equatable, Sendable {
    var type: String
    var target: String
  }

  static func relationships(_ xml: [UInt8], part: String, base: String) throws -> [String: Relationship] {
    var result: [String: Relationship] = [:]
    try FilesXMLScanner.scan(xml, part: part) { name, attributes in
      guard name == "Relationship", let id = attributes["Id"], let target = attributes["Target"],
        attributes["TargetMode"]?.lowercased() != "external"
      else { return }
      result[id] = Relationship(type: attributes["Type"] ?? "", target: resolve(target, base: base))
    }
    return result
  }

  static func parentDirectory(_ path: String) -> String {
    var parts = path.split(separator: "/", omittingEmptySubsequences: true)
    guard !parts.isEmpty else { return "" }
    parts.removeLast()
    return parts.joined(separator: "/")
  }

  static func resolve(_ target: String, base: String) -> String {
    let combined = target.hasPrefix("/") ? target : (base.isEmpty ? target : base + "/" + target)
    var stack: [Substring] = []
    for part in combined.split(separator: "/", omittingEmptySubsequences: true) {
      if part == "." { continue }
      if part == ".." {
        if !stack.isEmpty { stack.removeLast() }
        continue
      }
      stack.append(part)
    }
    return stack.joined(separator: "/")
  }

  static func sharedStrings(_ xml: [UInt8], part: String, limits: FilesWorkbookLimits) throws -> [String] {
    var strings: [String] = []
    var current: String?
    var inText = false
    var inPhonetic = false
    try FilesXMLScanner.scan(
      xml, part: part,
      open: { name, _ in
        switch name {
        case "si":
          guard strings.count < limits.maxSharedStrings else {
            throw FilesWorkbookError.tooLarge("more than \(limits.maxSharedStrings) shared strings")
          }
          current = ""
        case "t": inText = current != nil
        case "rPh": inPhonetic = true
        default: break
        }
      },
      close: { name in
        switch name {
        case "si":
          strings.append(unescape(current ?? ""))
          current = nil
        case "t": inText = false
        case "rPh": inPhonetic = false
        default: break
        }
      },
      text: { text in
        if inText, !inPhonetic { current? += text }
      })
    return strings
  }

  static func parseStyles(_ xml: [UInt8], part: String) throws -> [Style] {
    var formats: [Int: String] = [:]
    var styles: [Style] = []
    var inCellXfs = false
    try FilesXMLScanner.scan(
      xml, part: part,
      open: { name, attributes in
        switch name {
        case "numFmt":
          if let id = attributes["numFmtId"].flatMap({ Int($0) }), let code = attributes["formatCode"] {
            formats[id] = code
          }
        case "cellXfs": inCellXfs = true
        case "xf" where inCellXfs:
          let id = attributes["numFmtId"].flatMap { Int($0) }
          styles.append(Style(numberFormatID: id, template: nil))
        default: break
        }
      },
      close: { name in if name == "cellXfs" { inCellXfs = false } })
    return styles.map { style in
      var style = style
      if let id = style.numberFormatID { style.template = formats[id] }
      return style
    }
  }

  static func unescape(_ text: String) -> String {
    guard text.contains("_x") else { return text }
    var result = ""
    var rest = Substring(text)
    while let range = rest.range(of: "_x") {
      result += rest[..<range.lowerBound]
      let after = rest[range.upperBound...]
      let hex = after.prefix(4)
      if hex.count == 4, after.dropFirst(4).first == "_", hex.allSatisfy(\.isHexDigit),
        let value = UInt16(hex, radix: 16)
      {
        result += String(utf16CodeUnits: [value], count: 1)
        rest = after.dropFirst(5)
      } else {
        result += "_x"
        rest = after
      }
    }
    return result + rest
  }

  // MARK: Cells

  static let builtInDateFormatIDs: Set<Int> = Set(
    [14, 15, 16, 17, 18, 19, 20, 21, 22, 45, 46, 47] + Array(27...36) + Array(50...58) + Array(71...81))

  static let dateTokens: Set<String> = [
    "s", "ss", "m", "mm", "h", "hh", "am", "pm", "a", "p", "d", "dd", "ddd", "dddd", "aaa", "aaaa",
    "aaaaa", "mmm", "mmmm", "mmmmm", "y", "yy", "yyyy", "e", "ee", "eeee",
  ]

  func isDateStyle(_ style: Style) -> Bool {
    guard let id = style.numberFormatID else { return false }
    if Self.builtInDateFormatIDs.contains(id) { return true }
    guard let template = style.template else { return false }
    return Self.isDateFormatTemplate(template)
  }

  static func isDateFormatTemplate(_ template: String) -> Bool {
    var value = template.lowercased()
    if value.hasSuffix(";@") { value.removeLast(2) }
    value = replacing(value, #"\\."#, " ")
    return value.split(separator: ";", omittingEmptySubsequences: false).contains { section in
      var part = String(section)
      part = replacing(part, #""[^"]*""#, " ")
      part = replacing(part, #"(\[?[smhd]{1,2}\]?)[\.\,]00?0?"#, "$1")
      part = replacing(part, #"\[([smhd]{1,2})\]"#, "$1")
      part = replacing(part, #"\[[^\]]*\]"#, "")
      var tokens: [String] = []
      var token = ""
      for character in part {
        if ("a"..."z").contains(character) || "0#?%".contains(character) {
          token.append(character)
        } else if !token.isEmpty {
          tokens.append(token)
          token = ""
        }
      }
      if !token.isEmpty { tokens.append(token) }
      return !tokens.isEmpty && tokens.allSatisfy(dateTokens.contains)
    }
  }

  private static func replacing(_ text: String, _ pattern: String, _ template: String) -> String {
    guard let regex = try? NSRegularExpression(pattern: pattern) else { return text }
    return regex.stringByReplacingMatches(
      in: text, range: NSRange(text.startIndex..., in: text), withTemplate: template)
  }

  /// `nil` is an empty cell; a thrown code mirrors read-excel-file's non-recoverable cell errors.
  func cellText(type: String?, style: String?, value: String?, inline: String?) throws -> String? {
    let text: String?
    switch type ?? "n" {
    case "str": text = value
    case "inlineStr": text = inline
    case "s":
      guard let value, !value.isEmpty else { return nil }
      guard let number = Double(value.trimmingCharacters(in: .whitespaces)), number >= 0,
        number.rounded() == number, number < Double(sharedStrings.count)
      else { throw CellError.valueInvalid }
      text = sharedStrings[Int(number)]
    case "b":
      guard let value, !value.isEmpty else { return nil }
      if value == "1" { return "true" }
      if value == "0" { return "false" }
      throw CellError.valueInvalid
    case "e": return nil
    case "d":
      guard let value, !value.isEmpty else { return nil }
      guard let milliseconds = Self.parseISODate(value), let iso = Self.isoString(milliseconds: milliseconds)
      else { throw CellError.valueInvalid }
      return iso
    case "n":
      guard let value, !value.isEmpty else { return nil }
      if let style {
        guard let id = Int(style), styles.indices.contains(id) else { throw CellError.formatInvalid }
        if isDateStyle(styles[id]) {
          guard let serial = Double(value.trimmingCharacters(in: .whitespaces)) else {
            throw CellError.valueInvalid
          }
          guard let iso = Self.isoString(milliseconds: Self.excelTimestamp(serial, epoch1904: epoch1904))
          else { throw CellError.valueInvalid }
          return iso
        }
      }
      return value
    default: throw CellError.typeInvalid
    }
    guard let text, !text.isEmpty else { return nil }
    return text
  }

  enum CellError: String, Error {
    case valueInvalid = "VALUE_INVALID"
    case formatInvalid = "FORMAT_INVALID"
    case typeInvalid = "TYPE_INVALID"
  }

  static func excelTimestamp(_ serial: Double, epoch1904: Bool) -> Double {
    let day = 86_400_000.0
    let shifted = epoch1904 ? serial + 1462 : serial
    return ((shifted - 25569) * day).rounded(.down)
  }

  static func isoString(milliseconds: Double) -> String? {
    guard milliseconds.isFinite, abs(milliseconds) <= 8.64e15 else { return nil }
    let total = Int64(milliseconds.rounded(.down))
    let days = Int64((Double(total) / 86_400_000).rounded(.down))
    var remainder = total - days * 86_400_000
    let hour = remainder / 3_600_000
    remainder %= 3_600_000
    let minute = remainder / 60_000
    remainder %= 60_000
    let second = remainder / 1000
    let millisecond = remainder % 1000
    let z = days + 719_468
    let era = (z >= 0 ? z : z - 146_096) / 146_097
    let dayOfEra = z - era * 146_097
    let yearOfEra = (dayOfEra - dayOfEra / 1460 + dayOfEra / 36524 - dayOfEra / 146_096) / 365
    let dayOfYear = dayOfEra - (365 * yearOfEra + yearOfEra / 4 - yearOfEra / 100)
    let monthPrime = (5 * dayOfYear + 2) / 153
    let day = dayOfYear - (153 * monthPrime + 2) / 5 + 1
    let month = monthPrime < 10 ? monthPrime + 3 : monthPrime - 9
    let year = yearOfEra + era * 400 + (month <= 2 ? 1 : 0)
    let yearText =
      (0...9999).contains(year)
      ? pad(year, 4) : (year < 0 ? "-" : "+") + pad(abs(year), 6)
    return
      "\(yearText)-\(pad(month, 2))-\(pad(day, 2))T\(pad(hour, 2)):\(pad(minute, 2)):\(pad(second, 2)).\(pad(millisecond, 3))Z"
  }

  private static func pad(_ value: Int64, _ width: Int) -> String {
    let text = String(value)
    return String(repeating: "0", count: max(0, width - text.count)) + text
  }

  private static let isoPattern = try? NSRegularExpression(
    pattern:
      #"^(\d{4})-(\d{2})-(\d{2})(?:[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,9}))?)?(Z|[+-]\d{2}:?\d{2})?)?$"#)

  /// ISO 8601 subset accepted by JS `new Date(string)`; zone-less date-times use the local zone like JS.
  static func parseISODate(_ text: String) -> Double? {
    guard let regex = isoPattern,
      let match = regex.firstMatch(in: text, range: NSRange(text.startIndex..., in: text))
    else { return nil }
    func group(_ index: Int) -> String? {
      guard let range = Range(match.range(at: index), in: text) else { return nil }
      return String(text[range])
    }
    guard let year = group(1).flatMap({ Int($0) }), let month = group(2).flatMap({ Int($0) }),
      let day = group(3).flatMap({ Int($0) }), (1...12).contains(month), (1...31).contains(day)
    else { return nil }
    let hour = group(4).flatMap { Int($0) } ?? 0
    let minute = group(5).flatMap { Int($0) } ?? 0
    let second = group(6).flatMap { Int($0) } ?? 0
    guard hour <= 24, minute < 60, second < 60 else { return nil }
    let fraction = group(7).map { Double("0." + $0) ?? 0 } ?? 0
    var calendar = Calendar(identifier: .gregorian)
    calendar.timeZone = TimeZone(identifier: "UTC") ?? .current
    guard
      let date = calendar.date(
        from: DateComponents(year: year, month: month, day: day, hour: hour, minute: minute, second: second)),
      calendar.component(.day, from: date) == day
    else { return nil }
    var milliseconds = (date.timeIntervalSince1970 + fraction) * 1000
    if let zone = group(8) {
      if zone != "Z" {
        let digits = zone.dropFirst().filter(\.isNumber)
        guard digits.count == 4, let hours = Int(digits.prefix(2)), let minutes = Int(digits.suffix(2)) else {
          return nil
        }
        let offset = Double(hours * 3600 + minutes * 60) * 1000
        milliseconds += zone.hasPrefix("+") ? -offset : offset
      }
    } else if group(4) != nil {
      let local = Date(timeIntervalSince1970: milliseconds / 1000)
      milliseconds -= Double(TimeZone.current.secondsFromGMT(for: local)) * 1000
    }
    return milliseconds.rounded(.down)
  }
}

final class FilesWorkbookSheetBuilder {
  private let document: FilesWorkbookDocument
  private var inSheetData = false
  private var rows: [[String]] = []
  private var row: [String]?
  private var rowNumber: Int?
  private var cellAttributes: [String: String]?
  private var inValue = false
  private var valueText: String?
  private var inInline = false
  private var inText = false
  private var inPhonetic = false
  private var inlineText: String?
  private var cursor = (row: 0, column: 0)
  private var dataRowCount = 0
  private var dataColumnCount = 0
  private var truncatedRows = false
  private var truncatedColumns = false
  private var processed = 0

  init(document: FilesWorkbookDocument) {
    self.document = document
  }

  private var limits: FilesWorkbookLimits { document.limits }

  func open(_ name: String, _ attributes: [String: String]) throws {
    if name == "sheetData" {
      inSheetData = true
      return
    }
    guard inSheetData else { return }
    switch name {
    case "row":
      rowNumber = attributes["r"].flatMap { Int($0) }
      row = []
    case "c":
      cellAttributes = attributes
      valueText = nil
      inlineText = nil
    case "v" where cellAttributes != nil:
      inValue = true
      valueText = valueText ?? ""
    case "is" where cellAttributes != nil:
      inInline = true
      inlineText = ""
    case "t" where inInline: inText = true
    case "rPh" where inInline: inPhonetic = true
    default: break
    }
  }

  func text(_ text: String) throws {
    if inValue {
      valueText? += text
    } else if inText, !inPhonetic {
      inlineText? += text
    }
  }

  func close(_ name: String) throws {
    guard inSheetData else { return }
    switch name {
    case "sheetData":
      inSheetData = false
      throw FilesXMLScanner.Stop.finished
    case "v":
      inValue = false
    case "t": inText = false
    case "rPh": inPhonetic = false
    case "is":
      inInline = false
      inlineText = inlineText.map(FilesWorkbookDocument.unescape)
    case "c":
      try closeCell()
    case "row":
      try closeRow()
    default: break
    }
  }

  private func closeRow() throws {
    guard let current = row else { return }
    row = nil
    defer { rowNumber = nil }
    if let number = rowNumber {
      if number <= rows.count {
        throw FilesWorkbookError.invalidSpreadsheet(
          "Out-of-place <row/> number \(number) follows <row/> number \(rows.count)")
      }
      if number > limits.maxRows {
        truncatedRows = true
        throw FilesXMLScanner.Stop.finished
      }
      while number > rows.count + 1 { rows.append([]) }
    } else if rows.count >= limits.maxRows {
      truncatedRows = true
      throw FilesXMLScanner.Stop.finished
    }
    rows.append(current)
    if !current.isEmpty { dataRowCount = rows.count }
    processed += 1
    if processed % 256 == 0, Task.isCancelled { throw CancellationError() }
  }

  private func closeCell() throws {
    guard let attributes = cellAttributes else { return }
    cellAttributes = nil
    let fallbackRow = rowNumber ?? rows.count + 1
    let position = Self.address(attributes["r"]) ?? (fallbackRow, (row?.count ?? 0) + 1)
    if position.row < cursor.row || (position.row == cursor.row && position.column <= cursor.column) {
      throw FilesWorkbookError.invalidSpreadsheet(
        "Out-of-place <c/> at row \(position.row) col \(position.column) follows <c/> at row \(cursor.row) col \(cursor.column)"
      )
    }
    cursor = position
    if rowNumber == nil { rowNumber = position.row }
    if attributes["t"] == "str" { valueText = valueText.map(FilesWorkbookDocument.unescape) }
    let value: String?
    do {
      value = try document.cellText(
        type: attributes["t"], style: attributes["s"], value: valueText, inline: inlineText)
    } catch let error as FilesWorkbookDocument.CellError {
      throw FilesWorkbookError.invalidSpreadsheet(
        "<c/> at row \(position.row), col \(position.column): \(error.rawValue)")
    }
    guard let value, row != nil else { return }
    guard position.column <= limits.maxColumns else {
      truncatedColumns = true
      return
    }
    while position.column > (row?.count ?? 0) + 1 { row?.append("") }
    row?.append(value)
    dataColumnCount = max(dataColumnCount, position.column)
  }

  func finish(name: String) -> FilesWorkbookSheet {
    if let current = row, !current.isEmpty, rows.count < limits.maxRows {
      rows.append(current)
      dataRowCount = rows.count
    }
    var result = Array(rows.prefix(dataRowCount))
    for index in result.indices {
      if result[index].count > dataColumnCount { result[index].removeLast(result[index].count - dataColumnCount) }
      while result[index].count < dataColumnCount { result[index].append("") }
    }
    return FilesWorkbookSheet(
      name: name, rows: result, truncatedRows: truncatedRows, truncatedColumns: truncatedColumns)
  }

  static func address(_ reference: String?) -> (row: Int, column: Int)? {
    guard let reference, !reference.isEmpty else { return nil }
    var column = 0
    var digits = ""
    for character in reference.uppercased() {
      if let ascii = character.asciiValue, (65...90).contains(ascii), digits.isEmpty {
        column = column * 26 + Int(ascii - 64)
        if column > 16_384 { return nil }
      } else if character.isASCII, character.isNumber {
        digits.append(character)
      } else if character != "$" {
        return nil
      }
    }
    guard column > 0, let row = Int(digits), row > 0 else { return nil }
    return (row, column)
  }
}
