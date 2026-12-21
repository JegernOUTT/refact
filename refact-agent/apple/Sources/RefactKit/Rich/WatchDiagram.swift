import SwiftUI

/// Native, offline Watch rendering of the simplest Mermaid diagrams: sequence diagrams made only of
/// participants and plain messages, and single-path flowcharts. Anything else (notes, blocks, activations,
/// async or cross arrows, branches, shapes, styling, directives, oversized input) yields `nil`.
struct WatchDiagram: View {
  struct Message: Equatable { var from: String, to: String, text: String, dashed: Bool, head: Bool }
  struct Node: Equatable { var label: String, rounded: Bool }
  enum Content: Equatable {
    case sequence(participants: [String], messages: [Message])
    case flowchart(nodes: [Node], edges: [String])
  }

  static let maxBytes = 4_000, maxStatements = 24, maxItems = 10, maxText = 120

  let content: Content

  init?(code: String) {
    guard code.utf8.count <= Self.maxBytes else { return nil }
    var lines = code.split(whereSeparator: \.isNewline)
      .map { $0.trimmingCharacters(in: .whitespaces) }
      .filter { !$0.isEmpty && !($0.hasPrefix("%%") && !$0.hasPrefix("%%{")) }
    guard !lines.isEmpty, lines.count <= Self.maxStatements + 1 else { return nil }
    let header = lines.removeFirst()
    let words = (header.hasSuffix(";") ? String(header.dropLast()) : header).split(
      whereSeparator: \.isWhitespace)
    if header == "sequenceDiagram", let content = Self.sequence(lines) {
      self.content = content
    } else if let first = words.first, first == "flowchart" || first == "graph",
      words.count == 1 || (words.count == 2 && ["TD", "TB", "LR", "RL", "BT"].contains(words[1])),
      let content = Self.flowchart(lines)
    {
      self.content = content
    } else {
      return nil
    }
  }

  var title: String { if case .sequence = content { "Sequence diagram" } else { "Flowchart" } }

  var summary: String {
    switch content {
    case .sequence(let participants, let messages):
      let steps = messages.map { m in
        let style =
          m.dashed
          ? (m.head ? " (dotted)" : " (dotted, no arrowhead)") : (m.head ? "" : " (no arrowhead)")
        return "\(m.from) to \(m.to)\(style)" + (m.text.isEmpty ? "" : ": \(m.text)")
      }
      return "Participants: \(participants.joined(separator: ", ")). "
        + steps.joined(separator: ". ")
    case .flowchart(let nodes, let edges):
      let steps = nodes.indices.map { i in
        i == 0
          ? nodes[i].label
          : "then \(nodes[i].label)" + (edges[i - 1].isEmpty ? "" : " (\(edges[i - 1]))")
      }
      return "\(nodes.count) steps: " + steps.joined(separator: ", ")
    }
  }

  var body: some View {
    VStack(alignment: .leading, spacing: 6) {
      switch content {
      case .sequence(let participants, let messages):
        Text(verbatim: participants.joined(separator: " · "))
          .font(.caption2.weight(.semibold)).foregroundStyle(.secondary)
        ForEach(Array(messages.enumerated()), id: \.offset) { _, m in
          VStack(alignment: .leading, spacing: 1) {
            Text(
              verbatim:
                "\(m.from) \(m.head ? (m.dashed ? "⇢" : "→") : (m.dashed ? "┄" : "—")) \(m.to)"
            )
            .font(.caption2).foregroundStyle(.secondary)
            if !m.text.isEmpty { Text(verbatim: m.text).font(.footnote) }
          }
        }
      case .flowchart(let nodes, let edges):
        ForEach(Array(nodes.enumerated()), id: \.offset) { i, node in
          if i > 0 {
            HStack(spacing: 3) {
              Image(systemName: "arrow.down")
              if !edges[i - 1].isEmpty { Text(verbatim: edges[i - 1]) }
            }
            .font(.caption2).foregroundStyle(.secondary).padding(.leading, 6)
          }
          Text(verbatim: node.label).font(.footnote)
            .padding(.horizontal, 8).padding(.vertical, 3)
            .background(
              .quaternary,
              in: RoundedRectangle(cornerRadius: node.rounded ? 11 : 4, style: .continuous))
        }
      }
    }
    .fixedSize(horizontal: false, vertical: true)
    .frame(maxWidth: .infinity, alignment: .leading)
    .accessibilityElement(children: .ignore)
    .accessibilityLabel(Text(verbatim: title))
    .accessibilityValue(Text(verbatim: summary))
  }

  private static let arrows: [(token: String, dashed: Bool, head: Bool)] = [
    ("-->>", true, true), ("->>", false, true), ("-->", true, false), ("->", false, false),
  ]
  private static let shapes: [(open: String, close: String, rounded: Bool)] = [
    ("([", "])", true), ("[", "]", false), ("(", ")", true),
  ]

  private static func sequence(_ lines: [String]) -> Content? {
    var ids: [String] = []
    var names: [String: String] = [:]
    var messages: [Message] = []
    func note(_ id: String) {
      if names[id] == nil {
        ids.append(id)
        names[id] = id
      }
    }
    for line in lines {
      if let space = line.firstIndex(of: " "), ["participant", "actor"].contains(line[..<space]) {
        let rest = line[space...].trimmingCharacters(in: .whitespaces)
        let alias = rest.range(of: " as ")
        let id = alias.map { String(rest[..<$0.lowerBound]) } ?? rest
        let name = alias.map { rest[$0.upperBound...].trimmingCharacters(in: .whitespaces) } ?? rest
        guard isID(id), !name.isEmpty, isText(name) else { return nil }
        note(id)
        names[id] = name
        continue
      }
      guard let colon = line.firstIndex(of: ":"), let dash = line[..<colon].firstIndex(of: "-"),
        let arrow = arrows.first(where: { line[dash..<colon].hasPrefix($0.token) })
      else { return nil }
      let from = line[..<dash].trimmingCharacters(in: .whitespaces)
      let to = line[dash..<colon].dropFirst(arrow.token.count).trimmingCharacters(in: .whitespaces)
      let text = line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces)
      guard isID(from), isID(to), isText(text), !text.hasPrefix("wrap:"), !text.hasPrefix("nowrap:")
      else { return nil }
      note(from)
      note(to)
      messages.append(
        Message(from: from, to: to, text: text, dashed: arrow.dashed, head: arrow.head))
    }
    guard !messages.isEmpty, ids.count <= maxItems else { return nil }
    let resolved = messages.map { m in
      Message(
        from: names[m.from, default: m.from], to: names[m.to, default: m.to], text: m.text,
        dashed: m.dashed, head: m.head)
    }
    return .sequence(participants: ids.map { names[$0, default: $0] }, messages: resolved)
  }

  private static func flowchart(_ lines: [String]) -> Content? {
    var nodes: [String: Node] = [:]
    var order: [String] = []
    var next: [String: (String, String)] = [:]
    var targets: Set<String> = []
    for raw in lines {
      let line = Substring(raw.hasSuffix(";") ? String(raw.dropLast()) : raw)
      var i = line.startIndex
      guard var from = node(line, &i, &nodes, &order) else { return nil }
      while true {
        i = line[i...].firstIndex { !$0.isWhitespace } ?? line.endIndex
        if i == line.endIndex { break }
        guard line[i...].hasPrefix("-->") else { return nil }
        i = line[line.index(i, offsetBy: 3)...].firstIndex { !$0.isWhitespace } ?? line.endIndex
        var label = ""
        if line[i...].first == "|" {
          let body = line[line.index(after: i)...]
          guard let close = body.firstIndex(of: "|"), let text = Self.label(body[..<close]),
            !text.isEmpty
          else { return nil }
          label = text
          i = body[body.index(after: close)...].firstIndex { !$0.isWhitespace } ?? line.endIndex
        }
        guard let to = node(line, &i, &nodes, &order), to != from, next[from] == nil,
          !targets.contains(to)
        else { return nil }
        next[from] = (to, label)
        targets.insert(to)
        from = to
      }
    }
    guard let start = order.first(where: { !targets.contains($0) }), order.count <= maxItems else {
      return nil
    }
    var chain = [start]
    var edges: [String] = []
    while let edge = next[chain[chain.count - 1]], chain.count <= order.count {
      chain.append(edge.0)
      edges.append(edge.1)
    }
    guard !edges.isEmpty, chain.count == order.count else { return nil }
    return .flowchart(nodes: chain.compactMap { nodes[$0] }, edges: edges)
  }

  private static func node(
    _ line: Substring, _ i: inout Substring.Index, _ nodes: inout [String: Node],
    _ order: inout [String]
  ) -> String? {
    let end = line[i...].firstIndex { !($0.isLetter || $0.isNumber || $0 == "_") } ?? line.endIndex
    let id = String(line[i..<end])
    guard isID(id) else { return nil }
    i = end
    if let shape = shapes.first(where: { line[i...].hasPrefix($0.open) }) {
      let body = line[line.index(i, offsetBy: shape.open.count)...]
      guard body.first != "/", body.first != "\\", let close = body.range(of: shape.close),
        let text = label(body[..<close.lowerBound]), !text.isEmpty
      else { return nil }
      nodes[id] = Node(label: text, rounded: shape.rounded)
      i = close.upperBound
    } else if nodes[id] == nil {
      nodes[id] = Node(label: id, rounded: false)
    }
    if !order.contains(id) { order.append(id) }
    return id
  }

  private static func label(_ raw: Substring) -> String? {
    let t = raw.trimmingCharacters(in: .whitespaces)
    let quoted = t.count >= 2 && t.hasPrefix("\"") && t.hasSuffix("\"")
    let text = quoted ? String(t.dropFirst().dropLast()) : t
    return isText(text, also: quoted ? "\"" : "\"|[](){}") ? text : nil
  }

  private static func isID(_ s: String) -> Bool {
    !s.isEmpty && s.count <= 40 && s != "end"
      && s.allSatisfy { $0.isLetter || $0.isNumber || $0 == "_" }
  }

  private static func isText(_ s: String, also: String = "") -> Bool {
    s.count <= maxText && !s.contains { ";#<`\\".contains($0) || also.contains($0) }
  }
}
