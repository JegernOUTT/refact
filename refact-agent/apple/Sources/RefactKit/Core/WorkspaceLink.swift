import Foundation

enum WorkspaceLink: Equatable {
  case chat(String)
  case file(String)
  case app(String)
  init?(_ url: URL) {
    let value = url.absoluteString
    guard let prefix = ["refact://", "#/"].first(where: { value.hasPrefix($0) }) else { return nil }
    let pieces = value.dropFirst(prefix.count).split(
      separator: "/", maxSplits: 1, omittingEmptySubsequences: false)
    guard pieces.count == 2, !pieces[1].contains("?"), !pieces[1].contains("#"),
      let target = String(pieces[1]).removingPercentEncoding, !target.isEmpty
    else { return nil }
    switch pieces[0] {
    case "chat" where RichURLPolicy.isTargetID(target): self = .chat(target)
    case "app" where AppsText.isUUID(target): self = .app(target)
    case "file"
    where target.utf8.count <= 8192
      && !target.split(whereSeparator: { $0 == "/" || $0 == "\\" }).contains(where: { $0 == ".." || $0 == "." })
      && !target.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) }):
      self = .file(target)
    default: return nil
    }
  }
}
