import Foundation
import SwiftUI

// MARK: - Picker model (pure, platform independent)

/// Row badges shown next to a model id, mirroring web `modelBadges` for the roles the native caps
/// projection carries.
enum ModelPickerBadge: String, CaseIterable, Sendable {
  case defaultModel = "default"
  case reasoning, light, buddy, taskAgent, chat2
  case unavailable

  var title: String {
    switch self {
    case .defaultModel: return "Default"
    case .reasoning: return "Reasoning"
    case .light: return "Light"
    case .buddy: return "Buddy"
    case .taskAgent: return "Task Agent"
    case .chat2: return "Chat 2"
    case .unavailable: return "Unavailable"
    }
  }
}

/// Model capabilities (web `CapabilityIcons`), derived from the validated caps entry.
enum ModelPickerCapability: String, CaseIterable, Sendable {
  case reasoning
  case vision

  var title: String {
    switch self {
    case .reasoning: return "Reasoning"
    case .vision: return "Vision"
    }
  }

  var symbol: String {
    switch self {
    case .reasoning: return "brain"
    case .vision: return "eye"
    }
  }

  /// Extra words a search may use for the capability.
  var searchTerms: [String] {
    switch self {
    case .reasoning: return ["reasoning", "thinking"]
    case .vision: return ["vision", "images", "multimodal"]
    }
  }
}

struct ModelPickerRow: Identifiable, Equatable, Sendable {
  let id: String
  let displayName: String?
  let provider: String
  let providerTitle: String
  /// Formatted context window such as `200K`; nil when the catalog reports none.
  let context: String?
  let badges: [ModelPickerBadge]
  let capabilities: [ModelPickerCapability]
  /// The model the chat currently uses.
  let active: Bool
  /// False for a current model that is not in the selectable catalog (web shows it disabled).
  let available: Bool
  var pricing: String?

  /// VoiceOver label; always starts with the model id.
  var accessibilityLabel: String {
    var parts = [id]
    if let displayName { parts.append(displayName) }
    parts.append(providerTitle)
    if let context { parts.append("\(context) context") }
    if let pricing { parts.append(pricing) }
    parts += badges.map(\.title)
    parts += capabilities.map(\.title)
    if active { parts.append("Current") }
    return parts.joined(separator: ", ")
  }

  fileprivate var haystack: String {
    var words = [id, displayName ?? "", provider, providerTitle, context ?? ""]
    words += badges.map(\.rawValue) + badges.map(\.title)
    words += capabilities.flatMap(\.searchTerms)
    return ModelPickerLogic.fold(words.joined(separator: " "))
  }
}

struct ModelPickerSection: Identifiable, Equatable, Sendable {
  let id: String
  let title: String
  let rows: [ModelPickerRow]
}

/// Grouping, search, highlight and keyboard rules for `NativeModelPicker` (web
/// components/ui/ModelSelector). Kept free of SwiftUI so it is unit-testable.
enum ModelPickerLogic {
  /// Section id for a current model that is missing from the selectable catalog.
  static let currentSectionID = "current"

  /// Provider sections in web order with the default model first; a current model that is
  /// disabled, legacy or gone is listed first as an unavailable row. Filtered by `query`.
  static func sections(_ caps: ComposerCaps, current: String, query: String = "") -> [ModelPickerSection]
  {
    var sections = ComposerCatalog.groups(caps).map { group in
      ModelPickerSection(
        id: group.id, title: group.title,
        rows: group.models.map { row($0, caps: caps, current: current, available: true) })
    }
    if !current.isEmpty, !caps.selectable.contains(where: { $0.id == current }) {
      let entry: ModelPickerRow
      if let info = caps.models[current] {
        entry = row(info, caps: caps, current: current, available: false)
      } else {
        let provider = ComposerCatalog.provider(current)
        entry = ModelPickerRow(
          id: current, displayName: nil, provider: provider,
          providerTitle: ComposerCatalog.providerTitle(provider), context: nil,
          badges: [.unavailable], capabilities: [], active: true, available: false)
      }
      sections.insert(ModelPickerSection(id: currentSectionID, title: "Current", rows: [entry]), at: 0)
    }
    let tokens = self.tokens(query)
    guard !tokens.isEmpty else { return sections }
    return sections.compactMap { section in
      let rows = section.rows.filter { matches($0, tokens: tokens) }
      return rows.isEmpty ? nil : ModelPickerSection(id: section.id, title: section.title, rows: rows)
    }
  }

  static func row(_ model: ComposerModelInfo, caps: ComposerCaps, current: String, available: Bool)
    -> ModelPickerRow
  {
    var badges = [ModelPickerBadge]()
    if model.id == caps.defaultModel { badges.append(.defaultModel) }
    let roles: [(String, ModelPickerBadge)] = [
      ("chat_thinking_model", .reasoning), ("chat_light_model", .light), ("chat_buddy_model", .buddy),
      ("task_planner_agent_model", .taskAgent), ("chat_model_2", .chat2),
    ]
    for (key, badge) in roles where caps.roles[key] == model.id { badges.append(badge) }
    if !available { badges.append(.unavailable) }
    var capabilities = [ModelPickerCapability]()
    if model.supportsReasoning { capabilities.append(.reasoning) }
    if model.multimodal { capabilities.append(.vision) }
    let name = model.displayName.flatMap { $0.isEmpty || $0 == model.id ? nil : $0 }
    return ModelPickerRow(
      id: model.id, displayName: name, provider: model.provider,
      providerTitle: ComposerCatalog.providerTitle(model.provider),
      context: model.contextWindow > 0 ? ComposerFormat.tokens(model.contextWindow) : nil,
      badges: badges, capabilities: capabilities, active: model.id == current, available: available,
      pricing: model.pricing)
  }

  /// Case- and diacritic-insensitive search tokens; every token must match (a single-word query
  /// behaves like web's substring search).
  static func tokens(_ query: String) -> [String] {
    fold(query).split(whereSeparator: \.isWhitespace).map(String.init)
  }

  static func matches(_ row: ModelPickerRow, query: String) -> Bool {
    matches(row, tokens: tokens(query))
  }

  static func fold(_ text: String) -> String {
    text.folding(options: [.caseInsensitive, .diacriticInsensitive, .widthInsensitive], locale: nil)
  }

  private static func matches(_ row: ModelPickerRow, tokens: [String]) -> Bool {
    let haystack = row.haystack
    return tokens.allSatisfy { haystack.contains($0) }
  }

  /// Ids the keyboard can land on, in display order.
  static func selectableIDs(_ sections: [ModelPickerSection]) -> [String] {
    sections.flatMap { $0.rows.filter(\.available).map(\.id) }
  }

  /// Opening highlight: the current model when visible and no search is typed, else the first match.
  static func highlight(in sections: [ModelPickerSection], current: String, query: String) -> String? {
    let ids = selectableIDs(sections)
    if tokens(query).isEmpty, ids.contains(current) { return current }
    return ids.first
  }

  /// Keeps the highlight across live catalog updates, falling back to `highlight(in:)`.
  static func reconcile(
    _ highlighted: String?, in sections: [ModelPickerSection], current: String, query: String
  ) -> String? {
    if let highlighted, selectableIDs(sections).contains(highlighted) { return highlighted }
    return highlight(in: sections, current: current, query: query)
  }

  /// Arrow-key movement, clamped to the list; with no highlight Down starts at the top, Up at the end.
  static func move(_ highlighted: String?, by delta: Int, in ids: [String]) -> String? {
    guard !ids.isEmpty else { return nil }
    guard let highlighted, let index = ids.firstIndex(of: highlighted) else {
      return delta < 0 ? ids.last : ids.first
    }
    return ids[min(max(index + delta, 0), ids.count - 1)]
  }

  /// Return key: the highlighted model, else the first match so "type then Return" works.
  static func submission(_ highlighted: String?, in sections: [ModelPickerSection]) -> String? {
    let ids = selectableIDs(sections)
    if let highlighted, ids.contains(highlighted) { return highlighted }
    return ids.first
  }

  /// Trigger text: short id in the compact composer, full id with context window otherwise.
  static func triggerTitle(_ caps: ComposerCaps, current: String, compact: Bool) -> String {
    guard !current.isEmpty else { return "Select model" }
    if compact { return ComposerFormat.shortModel(current) }
    let context = caps.models[current]?.contextWindow ?? 0
    return context > 0 ? "\(current) · \(ComposerFormat.tokens(context))" : current
  }

  static func summary(_ count: Int) -> String {
    count == 1 ? "1 model" : "\(count) models"
  }

  /// Message when no rows are shown.
  static func emptyMessage(_ caps: ComposerCaps) -> String {
    caps.selectable.isEmpty ? "No models available" : "No models match your search."
  }
}

// MARK: - View

#if !os(watchOS)
  /// Searchable model picker for the composer: provider groups, context windows, capabilities,
  /// default / current state, keyboard navigation on Mac and a sheet-adapted popover on iPhone.
  /// Selection is reported through `select`; the caller owns the settings patch.
  struct NativeModelPicker: View {
    let caps: ComposerCaps
    let current: String
    let compact: Bool
    let select: (String) -> Void

    @State private var presented = false

    init(caps: ComposerCaps, current: String, compact: Bool, select: @escaping (String) -> Void) {
      self.caps = caps
      self.current = current
      self.compact = compact
      self.select = select
    }

    var body: some View {
      Button {
        presented = true
      } label: {
        ComposerSettingLabel(title: "Model", value: ModelPickerLogic.triggerTitle(caps, current: current, compact: compact), symbol: "cpu")
      }
      .composerRow()
      .accessibilityLabel("Model")
      .accessibilityValue(current)
      .accessibilityHint("Choose the chat model")
      .popover(isPresented: $presented) {
        ModelPickerPanel(caps: caps, current: current, choose: choose) { presented = false }
        #if os(iOS)
          .presentationCompactAdaptation(.sheet)
          .presentationDetents([.medium, .large])
          .presentationDragIndicator(.visible)
        #endif
      }
    }

    private func choose(_ id: String) {
      presented = false
      if id != current { select(id) }
    }
  }

  private struct ModelPickerPanel: View {
    let caps: ComposerCaps
    let current: String
    let choose: (String) -> Void
    let dismiss: () -> Void

    @State private var query = ""
    @State private var highlighted: String?
    @FocusState private var searchFocused: Bool

    init(
      caps: ComposerCaps, current: String, choose: @escaping (String) -> Void,
      dismiss: @escaping () -> Void
    ) {
      self.caps = caps
      self.current = current
      self.choose = choose
      self.dismiss = dismiss
    }

    private var sections: [ModelPickerSection] {
      ModelPickerLogic.sections(caps, current: current, query: query)
    }
    private var ids: [String] { ModelPickerLogic.selectableIDs(sections) }

    var body: some View {
      ScrollViewReader { proxy in
        panel(proxy)
          .onAppear {
            highlighted = ModelPickerLogic.highlight(in: sections, current: current, query: query)
            searchFocused = true
            if let highlighted { proxy.scrollTo(highlighted, anchor: .center) }
          }
          .onChange(of: query) { _, _ in
            highlighted = ModelPickerLogic.highlight(in: sections, current: current, query: query)
            if let highlighted { proxy.scrollTo(highlighted) }
          }
          .onChange(of: ids) { _, _ in
            highlighted = ModelPickerLogic.reconcile(
              highlighted, in: sections, current: current, query: query)
          }
      }
    }

    @ViewBuilder private func panel(_ proxy: ScrollViewProxy) -> some View {
      #if os(macOS)
        VStack(spacing: 0) {
          searchField(proxy).padding(10)
          Divider()
          list
          Divider()
          footer
        }
        .frame(width: 400, height: 460)
        .onExitCommand(perform: dismiss)
      #else
        NavigationStack {
          list
            .searchable(
              text: $query, placement: .navigationBarDrawer(displayMode: .always),
              prompt: "Search models")
            .onSubmit(of: .search, submit)
            .navigationTitle("Model")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
              ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: dismiss) }
            }
        }
        .frame(idealWidth: 420, idealHeight: 560)
      #endif
    }

    #if os(macOS)
      private func searchField(_ proxy: ScrollViewProxy) -> some View {
        HStack(spacing: 6) {
          Image(systemName: "magnifyingglass").foregroundStyle(.secondary).accessibilityHidden(true)
          TextField("Search models", text: $query)
            .textFieldStyle(.plain)
            .focused($searchFocused)
            .onSubmit(submit)
            .onKeyPress(.downArrow) { move(1, proxy) }
            .onKeyPress(.upArrow) { move(-1, proxy) }
            .accessibilityLabel("Search models")
          if !query.isEmpty {
            Button {
              query = ""
            } label: {
              Image(systemName: "xmark.circle.fill")
            }
            .buttonStyle(.plain)
            .foregroundStyle(.secondary)
            .accessibilityLabel("Clear search")
          }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(RoundedRectangle(cornerRadius: 7, style: .continuous).fill(Color.primary.opacity(0.06)))
      }

      private var footer: some View {
        HStack {
          Text(ModelPickerLogic.summary(ids.count))
          Spacer()
          Text("↑↓ to move · ↩ to choose · esc to close").accessibilityHidden(true)
        }
        .font(.caption)
        .foregroundStyle(.secondary)
        .padding(.horizontal, 12)
        .padding(.vertical, 6)
      }

      private func move(_ delta: Int, _ proxy: ScrollViewProxy) -> KeyPress.Result {
        highlighted = ModelPickerLogic.move(highlighted, by: delta, in: ids)
        if let highlighted { proxy.scrollTo(highlighted) }
        return .handled
      }
    #endif

    private var list: some View {
      let sections = self.sections
      return ScrollView {
        LazyVStack(alignment: .leading, spacing: 0, pinnedViews: [.sectionHeaders]) {
          if sections.isEmpty {
            VStack(spacing: 6) {
              Image(systemName: "magnifyingglass").font(.title3).accessibilityHidden(true)
              Text(ModelPickerLogic.emptyMessage(caps))
            }
            .foregroundStyle(.secondary)
            .frame(maxWidth: .infinity)
            .padding(.vertical, 32)
          }
          ForEach(sections) { section in
            Section {
              ForEach(section.rows) { row in
                ModelPickerRowView(row: row, highlighted: row.id == highlighted) { choose(row.id) }
                  .id(row.id)
                  .onHover { inside in
                    if inside, row.available { highlighted = row.id }
                  }
              }
            } header: {
              ModelPickerHeader(section: section)
            }
          }
        }
        .padding(.bottom, 6)
      }
      .accessibilityLabel("Models")
    }

    private func submit() {
      if let id = ModelPickerLogic.submission(highlighted, in: sections) { choose(id) }
    }
  }

  private struct ModelPickerHeader: View {
    let section: ModelPickerSection

    var body: some View {
      HStack {
        Text(section.title)
        Spacer()
        Text("\(section.rows.count)").monospacedDigit()
      }
      .font(.caption.weight(.semibold))
      .foregroundStyle(.secondary)
      .padding(.horizontal, 16)
      .padding(.top, 8)
      .padding(.bottom, 4)
      .frame(maxWidth: .infinity, alignment: .leading)
      .background(.bar)
      .accessibilityElement(children: .combine)
      .accessibilityLabel(section.title)
      .accessibilityAddTraits(.isHeader)
    }
  }

  private struct ModelPickerRowView: View {
    let row: ModelPickerRow
    let highlighted: Bool
    let action: () -> Void

    private var minHeight: CGFloat {
      #if os(macOS)
        return 36
      #else
        return 56
      #endif
    }

    var body: some View {
      Button(action: action) {
        HStack(spacing: 8) {
          Image(systemName: "checkmark")
            .font(.caption.weight(.bold))
            .foregroundStyle(Color.accentColor)
            .opacity(row.active ? 1 : 0)
            .frame(width: 14)
            .accessibilityHidden(true)
          VStack(alignment: .leading, spacing: 2) {
            Text(row.id)
              .font(.body.weight(row.active ? .semibold : .regular))
              .lineLimit(1)
              .truncationMode(.middle)
              .frame(maxWidth: .infinity, alignment: .leading)
            if let pricing = row.pricing { Text(pricing).font(.caption2).foregroundStyle(.secondary) }
            if row.displayName != nil || !row.badges.isEmpty {
              HStack(spacing: 4) {
                if let name = row.displayName {
                  Text(name).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                }
                ViewThatFits(in: .horizontal) {
                  HStack(spacing: 3) {
                    ForEach(row.badges, id: \.self) { ModelPickerBadgeView(badge: $0) }
                  }.fixedSize()
                  Text(row.badges.map(\.title).joined(separator: " · ")).font(.caption2)
                }
              }
            }
          }
          Spacer(minLength: 8)
          ForEach(row.capabilities, id: \.self) { capability in
            Image(systemName: capability.symbol)
              .font(.caption)
              .foregroundStyle(.secondary)
              .help(capability.title)
              .accessibilityHidden(true)
          }
          if let context = row.context {
            Text(context)
              .font(.caption.monospacedDigit())
              .foregroundStyle(.secondary)
              .frame(minWidth: 34, alignment: .trailing)
          }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .frame(maxWidth: .infinity, minHeight: minHeight, alignment: .leading)
        .background(
          RoundedRectangle(cornerRadius: 6, style: .continuous)
            .fill(highlighted ? Color.accentColor.opacity(0.16) : Color.clear))
        .contentShape(Rectangle())
      }
      .buttonStyle(.plain)
      .disabled(!row.available)
      .opacity(row.available ? 1 : 0.6)
      .padding(.horizontal, 6)
      .accessibilityLabel(row.accessibilityLabel)
      .accessibilityAddTraits(row.active ? .isSelected : [])
    }
  }

  private struct ModelPickerBadgeView: View {
    let badge: ModelPickerBadge

    var body: some View {
      Text(badge.title)
        .font(.caption2.weight(.medium))
        .padding(.horizontal, 5)
        .padding(.vertical, 1)
        .foregroundStyle(tint)
        .background(tint.opacity(0.14), in: Capsule())
    }

    private var tint: Color {
      switch badge {
      case .defaultModel: return .blue
      case .light, .reasoning, .buddy, .chat2, .taskAgent: return .secondary
      case .unavailable: return .orange
      }
    }
  }
#endif
