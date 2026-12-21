import Foundation

/// CSV/TSV parsing for the table preview (web uses papaparse). Quoted fields may contain the
/// delimiter, doubled quotes and newlines.
enum FilesDelimited {
  static let rowsPerPage = 100
  /// Larger files are shown as source instead of a table.
  static let maxPreviewBytes = 5 * 1024 * 1024

  static func parse(_ text: String, delimiter: Character) -> [[String]] {
    var rows: [[String]] = []
    var row: [String] = []
    var field = ""
    var quoted = false
    var atFieldStart = true
    var iterator = text.makeIterator()
    var pending: Character?
    func next() -> Character? {
      if let value = pending {
        pending = nil
        return value
      }
      return iterator.next()
    }
    while let character = next() {
      if quoted {
        if character == "\"" {
          if let following = next() {
            if following == "\"" {
              field.append("\"")
            } else {
              quoted = false
              pending = following
            }
          } else {
            quoted = false
          }
        } else {
          field.append(character)
        }
        continue
      }
      if character == "\"" && atFieldStart {
        quoted = true
        atFieldStart = false
      } else if character == delimiter {
        row.append(field)
        field = ""
        atFieldStart = true
      } else if character == "\n" || character == "\r\n" || character == "\r" {
        row.append(field)
        rows.append(row)
        row = []
        field = ""
        atFieldStart = true
      } else {
        field.append(character)
        atFieldStart = false
      }
    }
    if !field.isEmpty || !row.isEmpty || quoted {
      row.append(field)
      rows.append(row)
    }
    return rows
  }

  /// Spreadsheet-style column label: A, B, …, Z, AA, AB, …
  static func columnName(_ index: Int) -> String {
    var label = ""
    var n = index + 1
    while n > 0 {
      let remainder = (n - 1) % 26
      label = String(UnicodeScalar(UInt8(65 + remainder))) + label
      n = (n - 1) / 26
    }
    return label
  }

  struct Sort: Equatable {
    var column: Int
    var ascending: Bool
  }

  /// Row indices (into `rows`) after header exclusion, filtering and sorting.
  static func visibleRows(
    _ rows: [[String]], header: Bool, filter: String, column: Int?, sort: Sort?
  ) -> [Int] {
    let needle = filter.lowercased()
    var indices = rows.indices.filter { index in
      if header && index == 0 { return false }
      guard !needle.isEmpty else { return true }
      let cells = rows[index]
      if let column {
        return column < cells.count && cells[column].lowercased().contains(needle)
      }
      return cells.contains { $0.lowercased().contains(needle) }
    }
    if let sort {
      indices.sort { left, right in
        let a = sort.column < rows[left].count ? rows[left][sort.column] : ""
        let b = sort.column < rows[right].count ? rows[right][sort.column] : ""
        let order = a.localizedStandardCompare(b)
        if order == .orderedSame { return left < right }
        return sort.ascending ? order == .orderedAscending : order == .orderedDescending
      }
    }
    return indices
  }
}
