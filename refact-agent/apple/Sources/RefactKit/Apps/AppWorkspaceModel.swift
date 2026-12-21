import Foundation

// Portable chat app workspace (features/Apps/appWorkspace.ts) and the pin
// operation used when an app is opened from a chat (appWorkspacePersistence.ts
// plus workspaceSlice.pinAppToChat projected through appLayout.ts).

enum AppWorkspaceModel {
  static let maxBindings = 32

  static func empty() -> JSON {
    .object([
      "schema_version": .number(1), "revision": .number(0), "bindings": .array([]),
      "layout": .object([
        "kind": .string("leaf"),
        "tabs": .array([.object(["kind": .string("chat"), "ref": .string("self")])]),
      ]),
    ])
  }

  static func revision(_ workspace: JSON) -> Int { workspace["revision"].appsSafeCount ?? 0 }

  static func bindings(_ workspace: JSON) -> [(bindingID: String, appID: String)] {
    workspace["bindings"].array.compactMap { binding in
      guard let id = binding["binding_id"].string, let app = binding["app_id"].string else { return nil }
      return (id, app)
    }
  }

  /// `isAppWorkspace`.
  static func isValid(_ value: JSON) -> Bool {
    guard value.appsIsObject, value["schema_version"] == .number(1),
      value["revision"].appsSafeCount != nil, value["bindings"].appsIsArray,
      value["bindings"].array.count <= maxBindings
    else { return false }
    var ids: Set<String> = []
    for binding in value["bindings"].array {
      guard binding.appsIsObject, let id = binding["binding_id"].string, AppsText.isUUID(id),
        !ids.contains(id), let app = binding["app_id"].string, AppsText.isUUID(app),
        binding["params"].appsIsObject, binding["state"].appsIsObject
      else { return false }
      ids.insert(id)
    }
    var count = 0
    var leaves = 0
    var selfTabs = 0
    var used: Set<String> = []
    func layout(_ node: JSON, _ depth: Int) -> Bool {
      count += 1
      guard count <= 128, depth <= 6, node.appsIsObject else { return false }
      if node["kind"].string == "leaf" {
        leaves += 1
        let tabs = node["tabs"].array
        guard leaves <= 32, node["tabs"].appsIsArray, !tabs.isEmpty, tabs.count <= 16 else {
          return false
        }
        if node.appsHas("active") {
          guard let active = node["active"].appsSafeCount, active < tabs.count else { return false }
        }
        for tab in tabs {
          guard tab.appsIsObject else { return false }
          if tab["kind"].string == "chat" && tab["ref"].string == "self" {
            selfTabs += 1
            if selfTabs > 1 { return false }
            continue
          }
          guard tab["kind"].string == "app", let id = tab["binding_id"].string, ids.contains(id),
            !used.contains(id)
          else { return false }
          used.insert(id)
        }
        return true
      }
      let children = node["children"].array
      let sizes = node["sizes"].array
      guard node["kind"].string == "split",
        node["direction"].string == "horizontal" || node["direction"].string == "vertical",
        node["children"].appsIsArray, (2...8).contains(children.count), node["sizes"].appsIsArray,
        sizes.count == children.count,
        sizes.allSatisfy({ ($0.double ?? 0) > 0 && $0.double!.isFinite })
      else { return false }
      return children.allSatisfy { layout($0, depth + 1) }
    }
    return layout(value["layout"], 0)
  }

  private static func containsSelf(_ node: JSON) -> Bool {
    if node["kind"].string == "leaf" {
      return node["tabs"].array.contains { $0["kind"].string == "chat" && $0["ref"].string == "self" }
    }
    return node["children"].array.contains(where: containsSelf)
  }

  private static func replacingChatLeaf(_ node: JSON, with transform: (JSON) -> JSON) -> JSON {
    if node["kind"].string == "leaf" { return containsSelf(node) ? transform(node) : node }
    var copy = node
    copy["children"] = .array(node["children"].array.map { replacingChatLeaf($0, with: transform) })
    return copy
  }

  /// Ensures a binding for `appID` exists, placing new ones beside the chat like
  /// the web `pinAppToChat`. Returns nil when the workspace cannot take another binding.
  static func pin(_ workspace: JSON, appID: String, bindingID newID: String = AppsText.newUUID())
    -> (workspace: JSON, bindingID: String, created: Bool)?
  {
    guard isValid(workspace), AppsText.isUUID(appID), AppsText.isCanonicalUUID(newID) else { return nil }
    if let existing = bindings(workspace).first(where: { $0.appID == appID }) {
      return (workspace, existing.bindingID, false)
    }
    guard workspace["bindings"].array.count < maxBindings else { return nil }
    var next = workspace
    next["bindings"] = .array(
      workspace["bindings"].array + [
        .object([
          "binding_id": .string(newID), "app_id": .string(appID), "params": .object([:]),
          "state": .object([:]),
        ])
      ])
    let tab: JSON = .object(["kind": .string("app"), "binding_id": .string(newID)])
    let pane: JSON = .object(["kind": .string("leaf"), "tabs": .array([tab]), "active": .number(0)])
    let split = { (leaf: JSON) -> JSON in
      .object([
        "kind": .string("split"), "direction": .string("horizontal"),
        "sizes": .array([.number(0.5), .number(0.5)]), "children": .array([leaf, pane]),
      ])
    }
    let layout = workspace["layout"]
    var candidates: [JSON] = []
    candidates.append(containsSelf(layout) ? replacingChatLeaf(layout, with: split) : split(layout))
    candidates.append(
      replacingChatLeaf(layout) { leaf in
        var copy = leaf
        copy["tabs"] = .array(leaf["tabs"].array + [tab])
        return copy
      })
    candidates.append(layout)
    for candidate in candidates {
      var attempt = next
      attempt["layout"] = candidate
      if isValid(attempt) { return (attempt, newID, true) }
    }
    return nil
  }
}
