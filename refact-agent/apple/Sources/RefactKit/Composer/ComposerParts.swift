import SwiftUI

#if !os(watchOS)
  struct PhoneComposerBudget {
    static let gap: CGFloat = 4
    let tools: CGFloat
    let actions: CGFloat
    let stacked: Bool

    init(width: CGFloat, minimumTools: CGFloat, minimumActions: CGFloat, idealActions: CGFloat) {
      stacked = width < minimumTools + Self.gap + minimumActions
      if stacked {
        tools = max(width, minimumTools)
        actions = max(width, minimumActions)
      } else {
        actions = min(max(minimumActions, idealActions), width - Self.gap - minimumTools)
        tools = width - Self.gap - actions
      }
    }
  }

  #if os(iOS)
    /// Keep the tools and primary actions mounted while changing rows.
    struct PhoneComposerActions: Layout {
      func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        frames(width: proposal.width, subviews: subviews).size
      }

      func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        let row = frames(width: bounds.width, subviews: subviews)
        let toolsY = row.stacked ? row.tools.height / 2 : bounds.height / 2
        let actionsY = row.stacked ? bounds.height - row.actions.height / 2 : bounds.height / 2
        subviews[0].place(at: CGPoint(x: bounds.minX, y: bounds.minY + toolsY), anchor: .leading,
          proposal: ProposedViewSize(row.tools))
        subviews[1].place(at: CGPoint(x: bounds.maxX, y: bounds.minY + actionsY), anchor: .trailing,
          proposal: ProposedViewSize(row.actions))
      }

      private func frames(width: CGFloat?, subviews: Subviews) -> (size: CGSize, tools: CGSize, actions: CGSize, stacked: Bool) {
        let minimum = ProposedViewSize(width: 0, height: nil)
        let idealActions = subviews[1].sizeThatFits(.unspecified).width
        let available = width.flatMap { $0.isFinite ? $0 : nil }
          ?? (subviews[0].sizeThatFits(.unspecified).width + PhoneComposerBudget.gap + idealActions)
        let budget = PhoneComposerBudget(width: available, minimumTools: subviews[0].sizeThatFits(minimum).width,
          minimumActions: subviews[1].sizeThatFits(minimum).width, idealActions: idealActions)
        let tools = subviews[0].sizeThatFits(ProposedViewSize(width: budget.tools, height: nil))
        let actions = subviews[1].sizeThatFits(ProposedViewSize(width: budget.actions, height: nil))
        let height = budget.stacked ? tools.height + PhoneComposerBudget.gap + actions.height : max(tools.height, actions.height)
        return (CGSize(width: max(available, tools.width, actions.width), height: height), tools, actions, budget.stacked)
      }
    }
  #endif

  struct ComposerSettingLabel: View {
    let title: String
    let value: String
    let symbol: String

    #if os(macOS)
      @Environment(\.composerInline) private var inline
    #endif

    var body: some View {
      #if os(macOS)
        if inline {
          HStack(spacing: 5) {
            Image(systemName: symbol).foregroundStyle(.tint)
            Text(value.isEmpty ? title : value).lineLimit(1).truncationMode(.middle)
            Image(systemName: "chevron.down").font(.caption2.weight(.semibold)).foregroundStyle(.secondary)
          }
          .font(.callout.weight(.medium))
          .padding(.horizontal, 8)
          .frame(minHeight: NativeLayout.target)
          .background(.quaternary.opacity(0.6), in: Capsule())
          .overlay { Capsule().strokeBorder(.quaternary).allowsHitTesting(false) }
          .contentShape(Capsule())
        } else {
          row
        }
      #else
        row
      #endif
    }

    private var row: some View {
      HStack(spacing: 10) {
        Label(title, systemImage: symbol).foregroundStyle(.primary).layoutPriority(1)
        Spacer(minLength: 0)
        if !value.isEmpty {
          Text(value).lineLimit(1).truncationMode(.middle).foregroundStyle(.secondary)
        }
        Image(systemName: "chevron.up.chevron.down").font(.footnote).foregroundStyle(.secondary)
      }
      .frame(maxWidth: .infinity, minHeight: NativeLayout.target)
      .contentShape(Rectangle())
    }
  }

  extension View {
    func composerRow() -> some View {
      self.buttonStyle(.plain).menuIndicator(.hidden)
    }

    func composerIconButton(prominent: Bool) -> some View {
      Group {
        if prominent {
          self.buttonStyle(.borderedProminent)
        } else {
          self.buttonStyle(.bordered)
        }
      }
      .buttonBorderShape(.circle)
      #if os(iOS)
        .controlSize(.large)
        .frame(minWidth: 44, minHeight: 44)
      #else
        .controlSize(.large)
      #endif
    }
  }

  struct ComposerNote: View {
    enum Tone { case warning, error, info }
    let text: String
    var tone: Tone = .info
    var action: (String, () -> Void)? = nil
    var dismiss: (() -> Void)? = nil

    var body: some View {
      HStack(alignment: .firstTextBaseline, spacing: 6) {
        Image(systemName: tone == .info ? "info.circle" : "exclamationmark.triangle.fill")
          .foregroundStyle(tone == .error ? Color.red : tone == .warning ? Color.orange : Color.secondary)
          .accessibilityHidden(true)
        Text(text)
          .fixedSize(horizontal: false, vertical: true)
          .frame(maxWidth: .infinity, alignment: .leading)
        if let action {
          Button(action.0, action: action.1).buttonStyle(.borderless)
        }
        if let dismiss {
          Button(action: dismiss) {
            Label("Dismiss", systemImage: "xmark").labelStyle(.iconOnly).actionTarget()
          }
          .buttonStyle(.borderless)
        }
      }
      .font(.caption)
      .padding(.horizontal, 4)
      .accessibilityElement(children: .contain)
    }
  }

  private extension ComposerContextUsage {
    var tint: Color {
      switch pressure {
      case .normal: return .secondary
      case .warning: return .orange
      case .full: return .red
      }
    }
  }

  struct ComposerContextRing: View {
    let usage: ComposerContextUsage

    var body: some View {
      ZStack {
        Circle().stroke(Color.secondary.opacity(0.25), lineWidth: 2.5)
        Circle()
          .trim(from: 0, to: usage.fraction)
          .stroke(usage.tint, style: StrokeStyle(lineWidth: 2.5, lineCap: .round))
          .rotationEffect(.degrees(-90))
      }
      .frame(width: 14, height: 14)
    }
  }

  struct ComposerContextGauge: View {
    let usage: ComposerContextUsage
    let detailed: Bool
    var inline = false
    @State private var showing = false

    private var summary: String {
      "\(ComposerFormat.tokens(usage.tokens)) of \(ComposerFormat.tokens(usage.limit)) tokens"
    }

    var body: some View {
      Button { showing = true } label: {
        if inline {
          gauge.actionTarget()
        } else {
          gauge.frame(maxWidth: .infinity, minHeight: NativeLayout.target, alignment: .leading).contentShape(Rectangle())
        }
      }
        .buttonStyle(.plain)
        .accessibilityLabel("Context usage details")
        .accessibilityValue(summary)
        .popover(isPresented: $showing) {
          VStack(alignment: .leading, spacing: 10) {
            HStack {
              Text("Context usage").font(.headline)
              Spacer()
              Button("Done") { showing = false }
            }
            ProgressView(value: usage.fraction)
            LabeledContent("Latest reported input", value: usage.tokens.formatted())
            LabeledContent("Context window", value: usage.limit.formatted())
            LabeledContent("Remaining", value: max(0, usage.limit - usage.tokens).formatted())
            Text("Includes cached input. New messages and reserved output may use more space.")
              .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
          }
          .padding().frame(idealWidth: 320, maxWidth: 400)
          .presentationDetents([.medium, .large])
          .presentationDragIndicator(.visible)
          .presentationCompactAdaptation(.sheet)
        }
    }

    private var gauge: some View {
      HStack(spacing: 5) {
        ComposerContextRing(usage: usage)
        if detailed {
          Text("\(ComposerFormat.tokens(usage.tokens))/\(ComposerFormat.tokens(usage.limit))")
            .lineLimit(1)
            .font(.caption.monospacedDigit())
            .foregroundStyle(usage.tint)
        }
      }
      .help("Context: \(summary)")
      .accessibilityElement(children: .ignore)
      .accessibilityLabel("Context usage")
      .accessibilityValue("\(summary), \(Int((usage.fraction * 100).rounded())) percent")
      .accessibilityHint(usage.pressure == .normal ? "" : "The context window is nearly full.")
    }
  }

  struct ComposerThumbnail: View {
    let image: ComposerImage
    let index: Int
    let remove: () -> Void

    var body: some View {
      ZStack(alignment: .topTrailing) {
        Group {
          if let thumbnail = image.thumbnail {
            Image(decorative: thumbnail, scale: 1).resizable().scaledToFill()
          } else {
            Image(systemName: "photo").foregroundStyle(.secondary)
          }
        }
        .frame(width: 48, height: 48)
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(.quaternary))
        .accessibilityLabel("Image \(index), \(image.width) by \(image.height)")
        Button(action: remove) {
          Image(systemName: "xmark.circle.fill")
            .symbolRenderingMode(.palette)
            .foregroundStyle(.white, .black.opacity(0.6))
            .frame(width: NativeLayout.target, height: NativeLayout.target, alignment: .topTrailing)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .offset(x: 5, y: -5)
        .accessibilityLabel("Remove image \(index)")
      }
      .padding(.top, 5)
      .padding(.trailing, 5)
    }
  }
#endif
