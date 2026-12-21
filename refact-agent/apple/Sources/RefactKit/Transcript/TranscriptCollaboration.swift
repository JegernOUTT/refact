import SwiftUI

struct TranscriptCollaboration: ViewModifier {
  let api: APIClient
  let chatID: String
  let bus: EventBus?
  let enabled: Bool
  @State private var model = CollaborationModel()

  private struct Session: Equatable {
    let chatID: String
    let connection: ObjectIdentifier
    let bus: ObjectIdentifier?
    let actorID: String?
    let baseURL: URL
  }

  func body(content: Content) -> some View {
    let session = Session(
      chatID: chatID, connection: ObjectIdentifier(api.session), bus: bus.map(ObjectIdentifier.init),
      actorID: CollaborationService.actorID(api.account), baseURL: api.baseURL)
    content
      .environment(\.collaborationModel, enabled ? model : nil)
      .onChange(of: session) { _, _ in
        model.stop()
        model = CollaborationModel()
      }
      .onDisappear { model.stop() }
      .task(id: enabled ? model.retryID : nil) {
        guard !Task.isCancelled else { return }
        guard enabled else { model.stop(); return }
        model.activate(CollaborationService(api: api, chatID: chatID).request)
        if let bus {
          await model.watch(bus.events("chat.collaboration", chatID: chatID))
        } else {
          await model.read()
        }
      }
  }
}

extension EnvironmentValues {
  @Entry var collaborationModel: CollaborationModel? = nil
  @Entry var dockedMessage: String? = nil
}

#if os(macOS)
private extension EnvironmentValues {
  @Entry var messageHovered = false
}
#endif

struct TranscriptActionScope: ViewModifier {
  #if os(macOS)
    @State private var hovered = false
  #endif

  func body(content: Content) -> some View {
    #if os(macOS)
      content
        .environment(\.messageHovered, hovered)
        .onHover { hovered = $0 }
    #else
      content
    #endif
  }
}

extension TranscriptItem {
  var messageSource: String { TranscriptWire.text(message["content"]) }

  var discussionMessageID: String? {
    guard kind == .user || kind == .assistant, view?.footer != false, !streaming,
      message["_streaming"].bool != true, !TranscriptBuilder.isDeferred(message),
      message.txWire("_ui_only").bool != true,
      message.txWire("event")["source"].string != "engine.chats.keyed_start",
      let id = message["message_id"].txNonBlank, id == message["message_id"].string
    else { return nil }
    if kind == .assistant, ChatWire.isEmptyContent(message["content"]),
      TranscriptAssistant.displayClass(message) == "empty" { return nil }
    return id
  }
}

extension TranscriptRow {
  var dockItem: TranscriptItem? {
    guard case .item(let item) = self, item.kind == .assistant, item.discussionMessageID != nil else { return nil }
    return item
  }
}

#if os(watchOS)
  struct WatchReplyMenu: View {
    let item: TranscriptItem?
    let rows: TranscriptSnapshot
    @Environment(\.collaborationModel) private var model
    @Environment(\.transcriptRevision) private var revision
    @State private var selected: DiscussionTarget?

    private func source(for target: DiscussionTarget) -> String? {
      for row in rows.reversed() {
        guard case .item(let reply) = row, reply.message["message_id"].string == target.messageID,
          reply.kind == .assistant, reply.discussionMessageID == target.messageID else { continue }
        return reply.messageSource
      }
      return nil
    }

    var body: some View {
      ZStack {
        if let id = item?.discussionMessageID, let model {
          Button { selected = DiscussionTarget(messageID: id) } label: {
            Image(systemName: model.readError == nil && model.liveError == nil ? "ellipsis" : "ellipsis.circle")
              .actionTarget().background(.fill.tertiary, in: Circle())
          }
          .buttonStyle(.plain)
          .accessibilityLabel("Message actions")
          .accessibilityValue(model.readError ?? model.liveError ?? "")
          .accessibilityIdentifier("latest-message-actions")
          .accessibilityHint("Actions for the last reply")
        }
      }
      .sheet(item: $selected) { target in
        if let model, let source = source(for: target) {
          WatchMessageSheet(model: model, target: target, source: source, revision: revision)
        }
      }
      .onChange(of: selected.map { model != nil && source(for: $0) != nil }) { _, available in
        if available == false { selected = nil }
      }
    }
  }

  private struct WatchMessageSheet: View {
    let model: CollaborationModel
    let target: DiscussionTarget
    let source: String
    let revision: String?
    @State private var failure: String?

    var body: some View {
      NavigationStack {
        ScrollView {
          if model.ready {
            NavigationLink("Reply in thread") {
              DiscussionSheet(model: model, target: target, source: source, revision: revision)
            }
            EmojiPicker(model: model, target: target.messageID, failure: $failure)
            if let failure { Text(failure).font(.caption).foregroundStyle(.red) }
          }
          if let error = model.readError ?? model.liveError {
            Text(error)
            Button("Retry collaboration", systemImage: "arrow.clockwise", action: model.retry)
          } else if !model.ready {
            Text("Loading replies…")
          }
        }.navigationTitle("Message actions")
      }
    }
  }
#endif

enum MessageActionPlacement { case all, chips, menu }

struct MessageCommands {
  let messageID: String
  let source: String
  let canDiscuss: Bool

  init?(_ item: TranscriptItem, ready: Bool) {
    guard let id = item.discussionMessageID else { return nil }
    messageID = id
    source = item.messageSource
    canDiscuss = ready
  }

  var canCopy: Bool { !source.isEmpty }

  static func fitsDirectActions(width: CGFloat) -> Bool { width >= 480 }
}

#if os(iOS)
struct TranscriptContextActions: ViewModifier {
  let item: TranscriptItem
  @Environment(\.collaborationModel) private var model
  @Environment(\.transcriptRevision) private var revision
  @State private var discussion: DiscussionTarget?
  @State private var reaction: DiscussionTarget?
  @State private var failure: String?

  func body(content: Content) -> some View {
    content
      .contextMenu {
        if let commands = MessageCommands(item, ready: model?.ready == true) {
          let id = commands.messageID
          if commands.canCopy {
            Button("Copy message", systemImage: "doc.on.doc") { RichPlatform.copy(commands.source) }
          }
          if commands.canDiscuss {
            Button("Reply in thread", systemImage: "bubble.left") { discussion = DiscussionTarget(messageID: id) }
            Button("Add reaction", systemImage: "face.smiling") { reaction = DiscussionTarget(messageID: id) }
          }
          if let model, model.readError != nil || model.liveError != nil {
            Button("Retry collaboration", systemImage: "arrow.clockwise", action: model.retry)
          }
        }
      } preview: {
        Label(item.kind == .user ? "Your message" : "Assistant reply", systemImage: "text.bubble")
          .padding()
      }
      .sheet(item: $discussion) { target in
        if let model, model.ready, target.messageID == item.discussionMessageID {
          DiscussionSheet(model: model, target: target, source: item.messageSource, revision: revision)
        }
      }
      .sheet(item: $reaction) { target in
        if let model, model.ready, target.messageID == item.discussionMessageID {
          EmojiPicker(model: model, target: target.messageID, failure: $failure)
            .presentationDetents([.medium, .large])
        }
      }
      .onChange(of: model?.ready == true ? item.discussionMessageID : nil) { _, _ in
        discussion = nil
        reaction = nil
        failure = nil
      }
  }
}
#endif

struct TranscriptMessageActions: View {
  let item: TranscriptItem
  var placement: MessageActionPlacement = .all
  @Environment(\.dockedMessage) private var dockedMessage
  @Environment(\.collaborationModel) private var model

  var body: some View {
    if let commands = MessageCommands(item, ready: model?.ready == true) {
      MessageActionBar(
        model: model, commands: commands,
        trailing: item.kind == .user, placement: item.key == dockedMessage ? .chips : placement
      ).id(commands.messageID)
    }
  }
}

private struct MessageActionBar: View {
  let model: CollaborationModel?
  let commands: MessageCommands
  let trailing: Bool
  let placement: MessageActionPlacement
  @Environment(\.transcriptRevision) private var revision
  @State private var discussion: DiscussionTarget?
  @State private var failure: String?
  @State private var picking = false
  #if os(macOS)
    @Environment(\.directMessageActions) private var directActions
    @Environment(\.messageHovered) private var hovered
    @Environment(\.accessibilityVoiceOverEnabled) private var voiceOver
    private enum Action { case copy, reply, menu }
    @FocusState private var focused: Action?

    private var reveal: Bool {
      hovered || focused != nil || voiceOver || picking || discussion != nil || failure != nil
        || model?.readError != nil || model?.liveError != nil
    }
  #else
    @State private var actions = false
  #endif

  private var messageID: String { commands.messageID }
  private var text: String { commands.source }
  private var target: DiscussionTarget { DiscussionTarget(messageID: messageID) }
  private var threads: [CollaborationSnapshot.Thread] {
    model?.snapshot?.threads[messageID]?.filter { !$0.replies.isEmpty } ?? []
  }
  private var hasChips: Bool {
    !threads.isEmpty || model?.snapshot?.reactions[messageID]?.isEmpty == false
  }

  var body: some View {
    if (model != nil || (RichPlatform.canCopy && !text.isEmpty)) && (placement != .chips || hasChips || failure != nil) {
      VStack(alignment: trailing ? .trailing : .leading, spacing: 2) {
        HStack(spacing: 2) {
          if placement != .menu, let model, model.ready, hasChips {
            ScrollView(.horizontal) {
              HStack(spacing: 6) {
                ForEach(threads) { thread in threadChip(thread) }
                ReactionChips(model: model, target: messageID, failure: $failure)
              }
            }
            .scrollIndicators(.hidden)
            .defaultScrollAnchor(trailing ? .trailing : .leading, for: .alignment)
          }
          #if os(macOS)
            if placement != .chips {
              HStack(spacing: 0) {
                if directActions && commands.canCopy {
                  RichCopyButton(text: text, label: "Copy message")
                    .focused($focused, equals: .copy)
                }
                if directActions && commands.canDiscuss {
                  RichIconButton(label: "Reply in thread", systemImage: "bubble.left") {
                    if model?.ready == true { discussion = target }
                  }
                  .focused($focused, equals: .reply)
                }
                controls.focused($focused, equals: .menu)
              }
              .frame(width: (directActions ? 3 : 1) * NativeLayout.target, alignment: trailing ? .leading : .trailing)
              .foregroundStyle(reveal ? Color.secondary : Color.clear)
              .tint(reveal ? Color.secondary : Color.clear)
              .allowsHitTesting(reveal)
            }
          #else
            if placement != .chips { controls }
            #if os(iOS)
              if placement == .chips, hasChips, let model, model.ready {
                reactionButton
                  .popover(isPresented: $picking) { picker(model) }
              }
            #endif
          #endif
        }
        .font(.callout)
        .foregroundStyle(.secondary)
        .buttonStyle(.plain)
        if let failure, placement != .menu {
          Text(failure).font(.caption).foregroundStyle(.red)
        }
      }
      .sheet(item: $discussion) { target in
        if let model {
          DiscussionSheet(model: model, target: target, source: text, revision: revision)
        }
      }
      .onChange(of: model?.revoked) { _, revoked in
        if revoked != false {
          discussion = nil
          failure = nil
          picking = false
          #if !os(macOS)
            actions = false
          #endif
        }
      }
    }
  }

  #if os(iOS)
    private var reactionButton: some View {
      Button { picking = true } label: {
        Label("Add reaction", systemImage: "face.smiling").labelStyle(.iconOnly).actionTarget()
      }.help("Add reaction")
    }

  #endif

  #if !os(watchOS)
    private func picker(_ model: CollaborationModel) -> some View {
      EmojiPicker(model: model, target: messageID, failure: $failure)
        .frame(width: 252)
        #if os(iOS)
          .presentationCompactAdaptation(.popover)
        #endif
    }
  #endif

  @ViewBuilder private var controls: some View {
    #if os(iOS)
      if let model, model.ready, hasChips, placement == .all {
        if model.snapshot?.thread(target)?.replies.isEmpty != false {
          Button { discussion = target } label: {
            Label("Reply in thread", systemImage: "bubble.left").labelStyle(.iconOnly).actionTarget()
          }.help("Reply in thread")
        }
        reactionButton
      }
    #endif
    menu
      #if !os(watchOS)
        .popover(isPresented: $picking) {
          if let model, model.ready {
            picker(model)
          }
        }
      #endif
  }

  private func threadChip(_ thread: CollaborationSnapshot.Thread) -> some View {
    let replies = TranscriptWire.plural(thread.replies.count, "reply", "replies")
    let label = thread.anchor.map { "\($0.kind) · \(replies)" } ?? replies
    return Button { discussion = thread.target } label: {
      HStack(spacing: 4) {
        Label(label, systemImage: "bubble.left.and.bubble.right")
        if thread.unread > 0 { Text("\(thread.unread) new").bold() }
      }
      .font(.caption).lineLimit(1).padding(.horizontal, 8).padding(.vertical, 4)
      .foregroundStyle(Color.accentColor)
      .background(Color.accentColor.opacity(0.1), in: Capsule()).actionTarget()
    }
  }

  private var menuIcon: some View {
    let error = model?.readError ?? model?.liveError
    #if os(iOS)
      return Label("Message actions", systemImage: error == nil ? "ellipsis.circle" : "exclamationmark.circle")
        .font(.footnote).foregroundStyle(.secondary)
        .symbolRenderingMode(.hierarchical)
        .labelStyle(.iconOnly).actionTarget().accessibilityValue(error ?? "")
    #else
      return Label("Message actions", systemImage: error == nil ? "ellipsis" : "ellipsis.circle")
        .labelStyle(.iconOnly).actionTarget().accessibilityValue(error ?? "")
    #endif
  }

  @ViewBuilder private var menu: some View {
    #if os(watchOS)
      Button { actions = true } label: { menuIcon }
        .sheet(isPresented: $actions) {
          if let model {
            WatchMessageSheet(model: model, target: target, source: text, revision: revision)
          }
        }
    #elseif os(iOS)
      Button { actions = true } label: { menuIcon }
        .accessibilityLabel("Message actions")
        .confirmationDialog("Message actions", isPresented: $actions) {
          if commands.canCopy { Button("Copy message") { RichPlatform.copy(text) } }
          if commands.canDiscuss {
            Button("Reply in thread") { discussion = target }
            Button("Add reaction") { picking = true }
          }
          if let model, model.readError != nil || model.liveError != nil {
            Button("Retry collaboration", action: model.retry)
          }
        } message: {
          if let model, let error = model.readError ?? model.liveError { Text(error) }
          else if model?.ready == false { Text("Loading replies…") }
        }
    #else
      Menu {
        if commands.canCopy {
          Button("Copy message", systemImage: "doc.on.doc") { RichPlatform.copy(text) }
        }
        if commands.canDiscuss {
          Button("Reply in thread", systemImage: "bubble.left") { discussion = target }
          Button("Add reaction", systemImage: "face.smiling") { picking = true }
        }
        status
      } label: { menuIcon }
      .menuIndicator(.hidden)
      .help("Message actions")
      .accessibilityLabel("Message actions")
    #endif
  }

  @ViewBuilder private var status: some View {
    if let model {
      if let error = model.readError ?? model.liveError {
        Text(error)
        Button("Retry collaboration", systemImage: "arrow.clockwise", action: model.retry)
      } else if !model.ready {
        Text("Loading replies…")
      }
    }
  }
}
