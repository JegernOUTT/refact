import Compression
import Foundation
import Testing

@testable import RefactKit

/// Contract: web `WorkbookFilePreview` reads `workbook_data` with read-excel-file 9.3
/// (`trim: false`, `parseNumber: identity`) and renders `cellText`; engine `files.rs` sends raw XLSX bytes.
enum WorkbookFixture {
  struct Writer {
    var bytes: [UInt8] = []
    mutating func u16(_ value: Int) { bytes += [UInt8(value & 0xFF), UInt8((value >> 8) & 0xFF)] }
    mutating func u32(_ value: UInt32) { for shift in [0, 8, 16, 24] { bytes.append(UInt8((value >> UInt32(shift)) & 0xFF)) } }
    mutating func raw(_ data: [UInt8]) { bytes += data }
  }

  static func deflate(_ raw: [UInt8]) -> [UInt8] {
    var output = [UInt8](repeating: 0, count: raw.count + 1024)
    let count = raw.withUnsafeBufferPointer { input in
      output.withUnsafeMutableBufferPointer { buffer in
        compression_encode_buffer(buffer.baseAddress!, buffer.count, input.baseAddress!, input.count, nil, COMPRESSION_ZLIB)
      }
    }
    return Array(output.prefix(count))
  }

  static func zip(
    _ parts: [(String, String)], deflate useDeflate: Bool = true, declared: [String: Int] = [:],
    flags: Int = 0, corrupt: String? = nil
  ) -> [UInt8] {
    var body = Writer()
    var central = Writer()
    for (name, xml) in parts {
      let raw = Array(xml.utf8)
      var payload = useDeflate ? deflate(raw) : raw
      if corrupt == name, !payload.isEmpty { payload[payload.count - 1] ^= 0xFF }
      let method = useDeflate ? 8 : 0
      let crc = FilesZipArchive.crc32(raw)
      let size = declared[name] ?? raw.count
      let nameBytes = Array(name.utf8)
      let offset = body.bytes.count
      body.u32(0x0403_4b50); body.u16(20); body.u16(flags); body.u16(method); body.u16(0); body.u16(0)
      body.u32(crc); body.u32(UInt32(payload.count)); body.u32(UInt32(size))
      body.u16(nameBytes.count); body.u16(0); body.raw(nameBytes); body.raw(payload)
      central.u32(0x0201_4b50); central.u16(20); central.u16(20); central.u16(flags); central.u16(method)
      central.u16(0); central.u16(0); central.u32(crc); central.u32(UInt32(payload.count)); central.u32(UInt32(size))
      central.u16(nameBytes.count); central.u16(0); central.u16(0); central.u16(0); central.u16(0); central.u32(0)
      central.u32(UInt32(offset)); central.raw(nameBytes)
    }
    let directoryOffset = body.bytes.count
    body.raw(central.bytes)
    body.u32(0x0605_4b50); body.u16(0); body.u16(0); body.u16(parts.count); body.u16(parts.count)
    body.u32(UInt32(central.bytes.count)); body.u32(UInt32(directoryOffset)); body.u16(0)
    return body.bytes
  }

  static let main = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
  static let rel = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"

  static func parts(
    sheets: [(name: String, body: String)], shared: [String]? = nil, styles: String? = nil,
    date1904: Bool = false, external: Bool = false
  ) -> [(String, String)] {
    var rels: [String] = []
    var sheetTags = ""
    for index in sheets.indices {
      let target =
        external
        ? #"https://example.invalid/s.xml" TargetMode="External"#
        : "worksheets/sheet\(index + 1).xml"
      rels.append(#"<Relationship Id="rId\#(index + 1)" Type="\#(rel)/worksheet" Target="\#(target)"/>"#)
      sheetTags += #"<sheet name="\#(sheets[index].name)" sheetId="\#(index + 1)" r:id="rId\#(index + 1)"/>"#
    }
    let properties = date1904 ? #"<workbookPr date1904="1"/>"# : ""
    var result: [(String, String)] = [
      ("_rels/.rels", #"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="\#(rel)/officeDocument" Target="xl/workbook.xml"/></Relationships>"#),
      ("xl/workbook.xml", #"<?xml version="1.0"?><workbook xmlns="\#(main)" xmlns:r="\#(rel)">\#(properties)<sheets>\#(sheetTags)</sheets></workbook>"#),
    ]
    if let shared {
      rels.append(#"<Relationship Id="rS" Type="\#(rel)/sharedStrings" Target="sharedStrings.xml"/>"#)
      result.append(("xl/sharedStrings.xml", #"<sst xmlns="\#(main)">\#(shared.joined())</sst>"#))
    }
    if let styles {
      rels.append(#"<Relationship Id="rT" Type="\#(rel)/styles" Target="/xl/styles.xml"/>"#)
      result.append(("xl/styles.xml", #"<styleSheet xmlns="\#(main)">\#(styles)</styleSheet>"#))
    }
    result.append(("xl/_rels/workbook.xml.rels", #"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">\#(rels.joined())</Relationships>"#))
    for (index, sheet) in sheets.enumerated() {
      result.append(("xl/worksheets/sheet\(index + 1).xml", #"<worksheet xmlns="\#(main)"><dimension ref="A1"/><sheetData>\#(sheet.body)</sheetData></worksheet>"#))
    }
    return result
  }

  static func inline(_ ref: String, _ text: String) -> String {
    #"<c r="\#(ref)" t="inlineStr"><is><t xml:space="preserve">\#(text)</t></is></c>"#
  }

  static let webEquivalent = parts(sheets: [
    ("Summary", #"<row r="1">\#(inline("A1", "Item"))\#(inline("B1", "Quantity"))</row><row r="2">\#(inline("A2", "  apples  "))<c r="B2"><v>42</v></c></row>"#),
    ("Details", #"<row r="2">\#(inline("C2", "Second worksheet cell"))</row>"#),
  ])

  static func open(_ parts: [(String, String)], limits: FilesWorkbookLimits = .standard, deflate: Bool = true) throws -> FilesWorkbookDocument {
    try FilesWorkbookDocument.open(base64: Data(zip(parts, deflate: deflate)).base64EncodedString(), limits: limits)
  }

  static func rows(_ body: String, shared: [String]? = nil, styles: String? = nil, date1904: Bool = false) throws -> [[String]] {
    try open(parts(sheets: [("S", body)], shared: shared, styles: styles, date1904: date1904)).sheet(at: 0).rows
  }

  static func failure(_ work: () throws -> Void) -> FilesWorkbookError? {
    do {
      try work()
      return nil
    } catch {
      return error as? FilesWorkbookError
    }
  }

  static let webFixturePath = URL(fileURLWithPath: #filePath)
    .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    .deletingLastPathComponent().deletingLastPathComponent()
    .appendingPathComponent("gui/src/__fixtures__/file-viewer.xlsx").path
}

struct FilesWorkbookContractTests {
  @Test(.enabled(if: FileManager.default.fileExists(atPath: WorkbookFixture.webFixturePath)))
  func readsTheWebFixtureLikeReadExcelFile() throws {
    let bytes = [UInt8](try Data(contentsOf: URL(fileURLWithPath: WorkbookFixture.webFixturePath)))
    let document = try FilesWorkbookDocument.open(bytes: bytes)
    #expect(document.sheetNames == ["Summary", "Details"])
    #expect(try document.sheet(at: 0).rows == [["Item", "Quantity"], ["  apples  ", "42"]])
    #expect(try document.sheet(at: 1).rows == [["", "", ""], ["", "", "Second worksheet cell"]])
  }

  @Test(arguments: [true, false])
  func deflatedAndStoredArchivesMatchTheWebContract(deflate: Bool) throws {
    let document = try WorkbookFixture.open(WorkbookFixture.webEquivalent, deflate: deflate)
    #expect(document.sheetNames == ["Summary", "Details"])
    #expect(try document.sheet(at: 1).rows == [["", "", ""], ["", "", "Second worksheet cell"]])
    #expect(try document.sheet(at: 0).rows == [["Item", "Quantity"], ["  apples  ", "42"]])
  }

  @Test func decodesCellTypesLikeCellText() throws {
    let shared = [
      "<si><r><t>Hello</t></r><r><t xml:space=\"preserve\"> World</t></r><rPh><t>ignored</t></rPh></si>",
      "<si><t>line_x000D_break</t></si>",
      "<si><t></t></si>",
    ]
    let styles = #"<numFmts count="1"><numFmt numFmtId="164" formatCode="yyyy\-mm\-dd"/></numFmts><cellXfs count="3"><xf numFmtId="0"/><xf numFmtId="14"/><xf numFmtId="164"/></cellXfs>"#
    let body = #"<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="b"><v>1</v></c><c r="C1" t="e"><f>1/0</f><v>#DIV/0!</v></c><c r="D1" t="str"><f>A1</f><v>x_x0041_y</v></c><c r="E1"><v>3.140</v></c><c r="F1" s="1"><v>45306</v></c><c r="G1" s="2"><v>45306.5</v></c><c r="H1" t="d"><v>2024-01-15T10:20:30Z</v></c><c r="I1" t="s"><v>1</v></c><c r="J1" t="b"><v>0</v></c><c r="K1" t="s"><v>2</v></c></row>"#
    let rows = try WorkbookFixture.rows(body, shared: shared, styles: styles)
    #expect(rows == [[
      "Hello World", "true", "", "xAy", "3.140", "2024-01-15T00:00:00.000Z", "2024-01-15T12:00:00.000Z",
      "2024-01-15T10:20:30.000Z", "line\rbreak", "false",
    ]])
  }

  @Test func honoursThe1904DateSystem() throws {
    let styles = #"<cellXfs><xf numFmtId="0"/><xf numFmtId="22"/></cellXfs>"#
    let rows = try WorkbookFixture.rows(#"<row r="1"><c r="A1" s="1"><v>0</v></c></row>"#, styles: styles, date1904: true)
    #expect(rows == [["1904-01-01T00:00:00.000Z"]])
  }

  @Test func keepsLeadingGapsAndDropsTrailingEmptyRowsAndColumns() throws {
    let body = #"<row r="2"><c r="B2" t="inlineStr"><is><t>b</t></is></c><c r="D2" t="str"><v></v></c></row><row r="4"><c r="A4" t="e"><v>#N/A</v></c></row><row r="6"/>"#
    #expect(try WorkbookFixture.rows(body) == [["", ""], ["", "b"]])
    #expect(try WorkbookFixture.rows("") == [])
  }

  @Test func reportsNonRecoverableCellErrorsLikeReadExcelFile() {
    let cases: [(String, String?, String)] = [
      (#"<row r="1"><c r="A1" t="s"><v>5</v></c></row>"#, nil, "<c/> at row 1, col 1: VALUE_INVALID"),
      (#"<row r="1"><c r="B1" t="q"><v>1</v></c></row>"#, nil, "<c/> at row 1, col 2: TYPE_INVALID"),
      (#"<row r="1"><c r="A1" s="9"><v>1</v></c></row>"#, "<cellXfs><xf numFmtId=\"0\"/></cellXfs>", "<c/> at row 1, col 1: FORMAT_INVALID"),
      (#"<row r="1"><c r="A1" t="b"><v>2</v></c></row>"#, nil, "<c/> at row 1, col 1: VALUE_INVALID"),
      (#"<row r="3"></row><row r="2"></row>"#, nil, "Out-of-place <row/> number 2 follows <row/> number 3"),
      (#"<row r="1"><c r="B1"><v>1</v></c><c r="A1"><v>2</v></c></row>"#, nil, "Out-of-place <c/> at row 1 col 1 follows <c/> at row 1 col 2"),
    ]
    for (body, styles, message) in cases {
      let error = WorkbookFixture.failure { _ = try WorkbookFixture.rows(body, shared: [], styles: styles) }
      #expect(error == .invalidSpreadsheet(message))
    }
  }

  @Test func malformedPayloadsFailInsteadOfRenderingEmptyTables() {
    #expect(WorkbookFixture.failure { _ = try FilesWorkbookDocument.open(base64: Data("PK\u{03}\u{04}".utf8).base64EncodedString()) } == .notArchive)
    #expect(WorkbookFixture.failure { _ = try FilesWorkbookDocument.open(base64: "not base64!") } == .invalidBase64)
    #expect(WorkbookFixture.failure { _ = try FilesWorkbookDocument.open(bytes: Array("hello world, not a zip".utf8)) } == .notArchive)
    let noWorkbook = WorkbookFixture.zip([("docProps/app.xml", "<x/>")])
    #expect(WorkbookFixture.failure { _ = try FilesWorkbookDocument.open(bytes: noWorkbook) } == .missingPart("the workbook part (xl/workbook.xml)"))
    let badXML = WorkbookFixture.parts(sheets: [("S", "<row r=\"1\"><c r=\"A1\"><v>1</v></row>")])
    guard case .invalidSpreadsheet(let detail)? = WorkbookFixture.failure({ _ = try WorkbookFixture.open(badXML).sheet(at: 0) }) else {
      Issue.record("expected an XML error")
      return
    }
    #expect(detail.hasPrefix("Invalid XML in xl/worksheets/sheet1.xml"))
  }

  @Test func sheetsLoadIndependentlyAndOutOfRangeSelectionFails() throws {
    let broken = WorkbookFixture.parts(sheets: [
      ("Broken", #"<row r="1"><c r="A1" t="s"><v>7</v></c></row>"#),
      ("Fine", #"<row r="1">\#(WorkbookFixture.inline("A1", "ok"))</row>"#),
    ])
    let document = try WorkbookFixture.open(broken)
    #expect(try document.sheet(at: 1).rows == [["ok"]])
    #expect(WorkbookFixture.failure { _ = try document.sheet(at: 0) } == .invalidSpreadsheet("<c/> at row 1, col 1: VALUE_INVALID"))
    #expect(WorkbookFixture.failure { _ = try document.sheet(at: 2) } == .invalidSpreadsheet("Worksheet 3 does not exist"))
  }

  @Test func externalRelationshipsAreNeverFollowed() throws {
    let document = try WorkbookFixture.open(WorkbookFixture.parts(sheets: [("Remote", "")], external: true))
    #expect(document.sheetPaths == [nil])
    #expect(try document.sheet(at: 0).rows == [])
  }

  @Test func decodesWorkbookDataFromTheReadResponse() throws {
    let base64 = Data(WorkbookFixture.zip(WorkbookFixture.webEquivalent)).base64EncodedString()
    let file = try FileContent(.object([
      "path": .string("/w/book.xlsx"), "size": .number(10), "binary": .bool(true), "content": .string(""),
      "workbook_data": .string(base64),
    ]))
    #expect(file.hasWorkbookData)
    #expect(file.workbookData == base64)
    let empty = try FileContent(.object(["path": .string("/w/a.xlsx"), "size": .number(0), "workbook_data": .string("")]))
    #expect(!empty.hasWorkbookData && empty.workbookData == nil)
  }
}

struct FilesWorkbookLimitTests {
  @Test func rejectsEntriesThatExpandBeyondTheLimit() {
    var limits = FilesWorkbookLimits.standard
    limits.maxEntryBytes = 64
    let error = WorkbookFixture.failure { _ = try WorkbookFixture.open(WorkbookFixture.webEquivalent, limits: limits) }
    guard case .tooLarge? = error else {
      Issue.record("expected tooLarge, got \(String(describing: error))")
      return
    }
  }

  @Test func rejectsArchivesAndPartBudgetsOverTheCaps() {
    var archiveLimit = FilesWorkbookLimits.standard
    archiveLimit.maxArchiveBytes = 128
    guard case .tooLarge? = WorkbookFixture.failure({ _ = try WorkbookFixture.open(WorkbookFixture.webEquivalent, limits: archiveLimit) }) else {
      Issue.record("expected archive cap")
      return
    }
    var totalLimit = FilesWorkbookLimits.standard
    totalLimit.maxTotalBytes = 200
    guard case .tooLarge? = WorkbookFixture.failure({ _ = try WorkbookFixture.open(WorkbookFixture.webEquivalent, limits: totalLimit) }) else {
      Issue.record("expected total cap")
      return
    }
  }

  @Test func rejectsOversizedDirectoryFieldsBeforeOffsetArithmetic() {
    var bytes = WorkbookFixture.zip([("x", "data")])
    let start = bytes.count - 6
    bytes.replaceSubrange(start..<(start + 4), with: [255, 255, 255, 127])
    #expect(WorkbookFixture.failure { _ = try FilesZipArchive(bytes: bytes, limits: .compact) }
      == .corrupt("central directory is out of bounds"))
    bytes[start + 3] = 255
    #expect(WorkbookFixture.failure { _ = try FilesZipArchive(bytes: bytes, limits: .compact) }
      == .unsupported("ZIP64 archives"))
  }

  @Test func detectsDeclaredSizeMismatchAndChecksumCorruption() {
    let sheet = "xl/worksheets/sheet1.xml"
    let lying = WorkbookFixture.zip(WorkbookFixture.webEquivalent, declared: [sheet: 10_000])
    let error = WorkbookFixture.failure { _ = try FilesWorkbookDocument.open(bytes: lying).sheet(at: 0) }
    #expect(error == .corrupt("\(sheet) does not inflate to its declared size"))
    let flipped = WorkbookFixture.zip(WorkbookFixture.webEquivalent, deflate: false, corrupt: sheet)
    #expect(WorkbookFixture.failure { _ = try FilesWorkbookDocument.open(bytes: flipped).sheet(at: 0) } == .corrupt("checksum mismatch in \(sheet)"))
  }

  @Test func rejectsEncryptedEntriesAndDocumentTypeDeclarations() {
    let encrypted = WorkbookFixture.zip(WorkbookFixture.webEquivalent, flags: 1)
    #expect(WorkbookFixture.failure { _ = try FilesWorkbookDocument.open(bytes: encrypted) } == .unsupported("encrypted workbooks"))
    var parts = WorkbookFixture.webEquivalent
    parts[1].1 = #"<?xml version="1.0"?><!DOCTYPE x [<!ENTITY a "aaaa">]><workbook/>"#
    #expect(WorkbookFixture.failure { _ = try WorkbookFixture.open(parts) } == .unsupported("XML document type declarations in xl/workbook.xml"))
  }

  @Test func truncatesRowsAndColumnsWithANotice() throws {
    var limits = FilesWorkbookLimits.compact
    limits.maxRows = 2
    limits.maxColumns = 2
    let body = (1...5).map { row in
      #"<row r="\#(row)">\#((1...4).map { WorkbookFixture.inline("\(FilesDelimited.columnName($0 - 1))\(row)", "r\(row)c\($0)") }.joined())</row>"#
    }.joined()
    let sheet = try WorkbookFixture.open(WorkbookFixture.parts(sheets: [("Big", body)]), limits: limits).sheet(at: 0)
    #expect(sheet.rows == [["r1c1", "r1c2"], ["r2c1", "r2c2"]])
    #expect(sheet.truncatedRows && sheet.truncatedColumns)
    #expect(sheet.limitNotice(limits: limits) == "Preview limited to the first 2 rows and first 2 columns.")
    let sparse = try WorkbookFixture.open(
      WorkbookFixture.parts(sheets: [("Far", #"<row r="1000000"><c r="A1000000"><v>1</v></c></row>"#)]), limits: limits
    ).sheet(at: 0)
    #expect(sparse.rows.isEmpty && sparse.truncatedRows)
  }

  @Test func capsWorksheetCount() {
    var limits = FilesWorkbookLimits.standard
    limits.maxSheets = 1
    #expect(WorkbookFixture.failure { _ = try WorkbookFixture.open(WorkbookFixture.webEquivalent, limits: limits) } == .tooLarge("more than 1 worksheets"))
  }

  @Test func compactLimitsAreStricterThanStandard() {
    let compact = FilesWorkbookLimits.compact
    let standard = FilesWorkbookLimits.standard
    #expect(compact.maxArchiveBytes < standard.maxArchiveBytes)
    #expect(compact.maxRows < standard.maxRows && compact.maxColumns < standard.maxColumns)
  }
}

struct FilesWorkbookFormatTests {
  @Test(arguments: [
    ("yyyy-mm-dd", true), ("d/m/yy h:mm", true), ("[$-409]h:mm:ss AM/PM;@", true), ("mm:ss.0", true),
    ("[h]:mm:ss", true), (#"dd"th"mmm"#, true), ("0.00", false), ("#,##0", false), ("General", false),
    ("0%", false), ("", false),
  ])
  func detectsDateTemplates(template: String, expected: Bool) {
    #expect(FilesWorkbookDocument.isDateFormatTemplate(template) == expected)
  }

  @Test func formatsTimestampsLikeToISOString() {
    #expect(FilesWorkbookDocument.isoString(milliseconds: 0) == "1970-01-01T00:00:00.000Z")
    #expect(FilesWorkbookDocument.isoString(milliseconds: -1) == "1969-12-31T23:59:59.999Z")
    #expect(FilesWorkbookDocument.isoString(milliseconds: 951_782_400_000) == "2000-02-29T00:00:00.000Z")
    #expect(FilesWorkbookDocument.isoString(milliseconds: .nan) == nil)
    #expect(FilesWorkbookDocument.excelTimestamp(25569.5, epoch1904: false) == 43_200_000)
    #expect(FilesWorkbookDocument.parseISODate("2024-01-15") == 1_705_276_800_000)
    #expect(FilesWorkbookDocument.parseISODate("2024-01-15T10:00:00+02:00") == 1_705_305_600_000)
    #expect(FilesWorkbookDocument.parseISODate("2024-02-30") == nil)
  }

  @Test func parsesCellAddressesAndEscapes() {
    let first = FilesWorkbookSheetBuilder.address("A1")
    #expect(first?.row == 1 && first?.column == 1)
    let absolute = FilesWorkbookSheetBuilder.address("$AB$12")
    #expect(absolute?.row == 12 && absolute?.column == 28)
    #expect(FilesWorkbookSheetBuilder.address("1A") == nil)
    #expect(FilesWorkbookDocument.unescape("a_x0009_b_x12_c") == "a\tb_x12_c")
    #expect(FilesWorkbookDocument.resolve("../media/a.png", base: "xl/worksheets") == "xl/media/a.png")
    #expect(FilesWorkbookDocument.resolve("/xl/styles.xml", base: "xl") == "xl/styles.xml")
  }
}
