import SwiftUI

struct ReactionChips: View {
  let model: CollaborationModel
  let target: String
  @Binding var failure: String?

  var body: some View {
    ForEach(model.snapshot?.reactions[target] ?? []) { group in
      let label = "\(group.emoji) \(group.names.count)"
      let names = group.names.joined(separator: ", ")
      Button {
        Task {
          failure = nil
          do { try await model.send(.react(target, emoji: group.emoji, add: !group.mine)) }
          catch is CancellationError { return }
          catch { failure = error.localizedDescription }
        }
      } label: {
        Text(label).font(.callout).monospacedDigit().lineLimit(1)
          .padding(.horizontal, 8).padding(.vertical, 3)
          .foregroundStyle(group.mine ? Color.accentColor : .primary)
          .background((group.mine ? Color.accentColor : .secondary).opacity(0.13), in: Capsule())
          .actionTarget()
      }
      .buttonStyle(.plain)
      .accessibilityLabel("\(label) — \(names)")
      .accessibilityHint(group.mine ? "Remove your reaction" : "Add your reaction")
      .accessibilityAddTraits(group.mine ? .isSelected : [])
      .disabled(!model.ready || model.sending)
      #if !os(watchOS)
        .help(names)
      #endif
    }
  }
}

struct EmojiPicker: View {
  let model: CollaborationModel
  let target: String
  @Binding var failure: String?
  @Environment(\.dismiss) private var dismiss

  var body: some View {
    let mine = Set((model.snapshot?.reactions[target] ?? []).filter(\.mine).map(\.emoji))
    LazyVGrid(columns: [GridItem(.adaptive(minimum: max(40, NativeLayout.target)), spacing: 2)], spacing: 2) {
      ForEach(CollaborationCommand.emoji, id: \.self) { emoji in
        let selected = mine.contains(emoji)
        Button {
          Task {
            failure = nil
            do {
              try await model.send(.react(target, emoji: emoji, add: !selected))
              dismiss()
            } catch is CancellationError { return }
            catch { failure = error.localizedDescription }
          }
        } label: {
          Text(emoji).font(.title3).actionTarget()
            .background(Color.accentColor.opacity(selected ? 0.2 : 0), in: Circle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(selected ? "Remove \(emoji)" : "React with \(emoji)")
        .accessibilityAddTraits(selected ? .isSelected : [])
      }
    }
    .disabled(!model.ready || model.sending)
    .padding(8)
    #if !os(watchOS)
      if let failure { Text(failure).font(.caption).foregroundStyle(.red).padding(8) }
    #endif
  }
}

struct DiscussionSheet: View {
  let model: CollaborationModel
  let target: DiscussionTarget
  let source: String
  let revision: String?
  @Environment(\.dismiss) private var dismiss
  @State private var failure: String?
  @State private var scrollID: String?

  private var thread: CollaborationSnapshot.Thread? { model.snapshot?.thread(target) }
  private var draft: Binding<String> {
    Binding(
      get: { model.drafts[target]?.text ?? "" },
      set: { model.edit($0, at: target, source: source, revision: revision) })
  }

  var body: some View {
    #if os(watchOS)
      ScrollView { contents; composer }.navigationTitle("Thread")
    #else
      NavigationStack {
        VStack(spacing: 0) {
          ScrollViewReader { reader in
            ScrollView { contents }
              .defaultScrollAnchor(.bottom, for: .initialOffset)
              .onChange(of: scrollID) { _, id in
                if let id { reader.scrollTo(id, anchor: .bottom) }
              }
          }
          Divider()
          composer
        }
        .navigationTitle("Thread")
        .compactDialogTitle()
        .toolbar {
          ToolbarItem(placement: .cancellationAction) { Button("Done") { dismiss() } }
          ToolbarItem(placement: .primaryAction) {
            Button("Refresh thread", systemImage: "arrow.clockwise") { model.refresh() }
              .labelStyle(.iconOnly)
          }
        }
      }
      #if os(macOS)
        .frame(minWidth: 380, idealWidth: 500, minHeight: 340, idealHeight: 520)
      #endif
    #endif
  }

  private var contents: some View {
    LazyVStack(alignment: .leading, spacing: 12) {
      if !source.isEmpty {
        Text(verbatim: needsReview ? source : TranscriptWire.clip(source, 300))
          .font(.callout).foregroundStyle(.secondary).lineLimit(needsReview ? nil : 4)
      }
      if let anchor = target.anchor {
        Label("\(anchor.kind) · \(anchor.resource)", systemImage: "scope")
          .lineLimit(2).font(.caption)
        Text(anchor.selection).lineLimit(3).font(.caption.monospaced())
      }
      if let thread {
        ViewThatFits(in: .horizontal) {
          HStack { threadActions(thread) }
          VStack { threadActions(thread) }
        }.font(.caption).disabled(!model.ready || model.sending)
      }
      Divider()
      if let replies = thread?.replies, !replies.isEmpty {
        ForEach(replies) { reply in
          DiscussionReply(model: model, reply: reply).id(reply.id)
        }
      } else if model.ready {
        Text("No replies yet").foregroundStyle(.secondary)
      }
    }
    .padding(NativeLayout.inset)
  }

  @ViewBuilder private func threadActions(_ thread: CollaborationSnapshot.Thread) -> some View {
    Button(thread.following ? "Unfollow" : "Follow", systemImage: thread.following ? "bell.slash" : "bell") {
      send(.follow(thread.id, following: !thread.following))
    }
    if thread.unread > 0 {
      Button("Mark as read", systemImage: "checkmark") { send(.markRead(thread.id)) }
    }
  }

  private func send(_ command: CollaborationCommand) {
    failure = nil
    Task {
      do { try await model.send(command) }
      catch is CancellationError { return }
      catch { failure = error.localizedDescription }
    }
  }

  private var needsReview: Bool {
    guard let draft = model.drafts[target] else { return false }
    return draft.needsReview || draft.source != source
  }

  private var composer: some View {
    let text = draft.wrappedValue.trimmingCharacters(in: .whitespacesAndNewlines)
    let tooLong = text.utf8.count > CollaborationCommand.replyLimit
    return VStack(alignment: .leading, spacing: 6) {
      if let error = failure ?? model.readError ?? model.liveError {
        Text(error).font(.caption).foregroundStyle(.red)
      } else if !model.ready {
        Text("Waiting for thread…").font(.caption).foregroundStyle(.secondary)
      }
      if needsReview {
        Text("The original message changed. Review it before sending this draft.").font(.callout)
        Button("I reviewed it") {
          model.review(target, source: source, revision: revision)
          failure = nil
        }.disabled(!model.ready || model.sending)
      }
      if tooLong { Text("Reply exceeds 64 KiB.").font(.caption).foregroundStyle(.red) }
      #if os(watchOS)
        TextField("Thread reply", text: draft).disabled(model.sending)
        submit.disabled(tooLong || text.isEmpty)
        Button("Refresh") { model.refresh() }
      #else
        HStack(alignment: .bottom) {
          TextField("Reply in thread", text: draft, axis: .vertical)
            .lineLimit(1...6).disabled(model.sending)
            #if os(iOS)
              .textFieldStyle(.plain).padding(.horizontal, 14).padding(.vertical, 10)
              .frame(minHeight: NativeLayout.target)
              .background(.fill.tertiary, in: RoundedRectangle(cornerRadius: 22))
            #else
              .textFieldStyle(.roundedBorder).controlSize(.large)
            #endif
          submit.disabled(tooLong || text.isEmpty)
        }
      #endif
    }.padding(NativeLayout.inset)
  }

  private var submit: some View {
    Button {
      failure = nil
      Task {
        do {
          try await model.reply(to: target, revision: revision, source: source)
          scrollID = thread?.replies.last?.id
        } catch is CancellationError { return }
        catch { failure = error.localizedDescription }
      }
    } label: {
      Label("Send reply", systemImage: "arrow.up.circle.fill")
        #if !os(watchOS)
          .labelStyle(.iconOnly).font(.title2).actionTarget()
        #endif
    }
    .disabled(!model.ready || model.sending || needsReview)
    #if !os(watchOS)
      .buttonStyle(.plain).foregroundStyle(Color.accentColor).help("Send reply")
      .keyboardShortcut(.return, modifiers: .command)
    #endif
  }
}

private struct DiscussionReply: View {
  let model: CollaborationModel
  let reply: CollaborationSnapshot.Reply
  @State private var picking = false
  @State private var failure: String?

  var body: some View {
    VStack(alignment: .leading, spacing: 4) {
      HStack {
        Text(reply.author.name).fontWeight(.semibold).lineLimit(1)
        Spacer(minLength: 4)
        Text(Date(timeIntervalSince1970: Double(reply.createdAtMs) / 1000), style: .time)
          .foregroundStyle(.secondary)
      }.font(.caption)
      TranscriptOutputText(text: reply.body, mono: false, lines: 20)
      HStack(spacing: 4) {
        Button { picking = true } label: {
          Label("React to reply", systemImage: "face.smiling").labelStyle(.iconOnly).actionTarget()
        }
        .buttonStyle(.plain).foregroundStyle(.secondary)
        #if os(watchOS)
          .sheet(isPresented: $picking) {
            ScrollView { EmojiPicker(model: model, target: reply.id, failure: $failure) }
          }
        #else
          .popover(isPresented: $picking) {
            EmojiPicker(model: model, target: reply.id, failure: $failure)
              .frame(width: 252)
              #if os(iOS)
                .presentationCompactAdaptation(.popover)
              #endif
          }
        #endif
        ScrollView(.horizontal) {
          HStack(spacing: 4) { ReactionChips(model: model, target: reply.id, failure: $failure) }
        }.scrollIndicators(.hidden)
      }
      if let failure { Text(failure).font(.caption).foregroundStyle(.red) }
    }
  }
}
